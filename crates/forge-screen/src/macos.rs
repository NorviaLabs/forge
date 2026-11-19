//! macOS: the screen and the user's mouse and keyboard through CoreGraphics.
//!
//! Coordinates are the display's global point space (the same one
//! `CGEventCreateMouseEvent` takes), origin at the main display's top-left.
//! Captures come back in backing pixels (twice the points on a Retina
//! display), so the screenshot crop is scaled by the image's own size.
//!
//! Two system permissions are required, and the app can only ask for them:
//! Screen Recording to read the display, Accessibility to post events. Both
//! are checked before the first capture; [`request_permissions`] shows the
//! system prompts when the user turns desktop control on.

use std::ffi::c_void;
use std::sync::Arc;

use core_foundation::array::CFArray;
use core_foundation::base::{CFRelease, CFType, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::number::CFNumber;
use core_foundation::string::{CFString, CFStringRef};
use core_graphics::base::{
    kCGBitmapByteOrder32Little, kCGImageAlphaFirst, kCGImageAlphaLast, kCGImageAlphaNoneSkipFirst,
    kCGImageAlphaNoneSkipLast, kCGImageAlphaPremultipliedFirst, kCGImageAlphaPremultipliedLast,
};
use core_graphics::display::CGDisplay;
use core_graphics::event::{
    CGEvent, CGEventTapLocation, CGEventType, CGKeyCode, CGMouseButton, KeyCode, ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::{CGPoint, CGRect, CGSize};
use core_graphics::image::CGImage;
use core_graphics::window::{
    kCGWindowBounds, kCGWindowListExcludeDesktopElements, kCGWindowListOptionOnScreenOnly,
    kCGWindowName, kCGWindowOwnerPID,
};
use foreign_types::ForeignType;

use crate::backend::{
    BackendError, Button, Frame, Point, Rect, ScreenBackend, Unsupported, WindowInfo,
};
use crate::keys::{keysym, KeyChord};
use crate::scale::{downscale_raw, RawLayout, Scaling};

const SHIFT: u64 = 0x0002_0000;
const CONTROL: u64 = 0x0004_0000;
const OPTION: u64 = 0x0008_0000;
const COMMAND: u64 = 0x0010_0000;

/// A CoreGraphics keyboard/mouse event for this machine's display.
pub struct MacBackend;

pub fn connect() -> Result<Arc<dyn ScreenBackend>, Unsupported> {
    if !screen_recording_allowed() {
        return Err(Unsupported::ScreenRecording);
    }
    if !accessibility_allowed() {
        return Err(Unsupported::Accessibility);
    }
    let display = CGDisplay::main();
    let bounds = display.bounds();
    if bounds.size.width < 1.0 || bounds.size.height < 1.0 {
        return Err(Unsupported::Connect(
            "the main display reports no size".into(),
        ));
    }
    Ok(Arc::new(MacBackend))
}

/// Ask macOS to add Forge to the two permission lists. Called when the user
/// turns desktop control on; the system shows one prompt per permission.
pub fn request_permissions() {
    if !screen_recording_allowed() {
        // SAFETY: no arguments; shows the Screen Recording prompt.
        unsafe { CGRequestScreenCaptureAccess() };
    }
    if !accessibility_allowed() {
        let key = CFString::new("AXTrustedCheckOptionPrompt");
        let value = CFBoolean::true_value();
        let options = CFDictionary::from_CFType_pairs(&[(key.as_CFType(), value.as_CFType())]);
        // SAFETY: a dictionary of the documented key and value.
        unsafe {
            AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef() as *const c_void);
        }
    }
}

fn screen_recording_allowed() -> bool {
    // SAFETY: no arguments; reads the current authorization.
    unsafe { CGPreflightScreenCaptureAccess() }
}

fn accessibility_allowed() -> bool {
    // SAFETY: no arguments; reads the current authorization.
    unsafe { AXIsProcessTrusted() }
}

fn event_error((): ()) -> BackendError {
    BackendError::Display("could not create an input event".into())
}

fn source() -> Result<CGEventSource, BackendError> {
    CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|()| BackendError::Display("could not open the input event source".into()))
}

impl ScreenBackend for MacBackend {
    fn description(&self) -> String {
        let bounds = CGDisplay::main().bounds();
        format!(
            "macOS display ({:.0} × {:.0} points)",
            bounds.size.width, bounds.size.height
        )
    }

    fn primary_area(&self) -> Result<Rect, BackendError> {
        let bounds = CGDisplay::main().bounds();
        Ok(Rect {
            x: bounds.origin.x.round() as i32,
            y: bounds.origin.y.round() as i32,
            width: bounds.size.width.round().max(1.0) as u32,
            height: bounds.size.height.round().max(1.0) as u32,
        })
    }

    fn capture(&self, area: Rect) -> Result<Frame, BackendError> {
        let (image, _) = capture_image(area)?;
        let layout = layout_of(&image)?;
        let (width, height) = (image.width() as u32, image.height() as u32);
        let scaling = Scaling {
            area,
            shot_width: width.max(1),
            shot_height: height.max(1),
        };
        let data = image.data();
        Ok(downscale_raw(
            data.bytes(),
            &layout,
            width,
            height,
            &scaling,
        ))
    }

    fn capture_scaled(&self, area: Rect, scaling: &Scaling) -> Result<Frame, BackendError> {
        let (image, _) = capture_image(area)?;
        let layout = layout_of(&image)?;
        let data = image.data();
        Ok(downscale_raw(
            data.bytes(),
            &layout,
            image.width() as u32,
            image.height() as u32,
            scaling,
        ))
    }

    fn pointer(&self) -> Result<Point, BackendError> {
        let event = CGEvent::new(source()?).map_err(event_error)?;
        let at = event.location();
        Ok(Point::new(at.x.round() as i32, at.y.round() as i32))
    }

    fn move_to(&self, point: Point) -> Result<(), BackendError> {
        let at = CGPoint::new(f64::from(point.x), f64::from(point.y));
        let event =
            CGEvent::new_mouse_event(source()?, CGEventType::MouseMoved, at, CGMouseButton::Left)
                .map_err(event_error)?;
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn button(&self, button: Button, pressed: bool) -> Result<(), BackendError> {
        let at = pointer_point()?;
        let (kind, which) = match (button, pressed) {
            (Button::Left, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
            (Button::Left, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            (Button::Right, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
            (Button::Right, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
            (Button::Middle, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
            (Button::Middle, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        };
        let event = CGEvent::new_mouse_event(source()?, kind, at, which).map_err(event_error)?;
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn scroll(&self, dx: i32, dy: i32) -> Result<(), BackendError> {
        // A positive wheel1 scrolls up; the tools' positive dy is down.
        let event = CGEvent::new_scroll_event(source()?, ScrollEventUnit::LINE, 2, -dy, dx, 0)
            .map_err(event_error)?;
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn key(&self, chord: &KeyChord) -> Result<(), BackendError> {
        if let Some((keycode, flag)) = lone_modifier(chord.key) {
            return tap_modifier(keycode, flag);
        }
        let mut flags = flags_of(chord);
        let (keycode, extra_shift) = match code_for_sym(chord.key) {
            Some((code, shift)) => (code, shift),
            None => {
                // Not on the US map (é, €): type the character itself.
                let Some(character) = char_of_sym(chord.key) else {
                    return Err(BackendError::Display(format!(
                        "no key for keysym 0x{:x}",
                        chord.key
                    )));
                };
                return type_unicode(&character.to_string());
            }
        };
        if extra_shift {
            flags |= SHIFT;
        }
        let event_flags = core_graphics::event::CGEventFlags::from_bits_truncate(flags);
        for down in [true, false] {
            let event =
                CGEvent::new_keyboard_event(source()?, keycode, down).map_err(event_error)?;
            event.set_flags(event_flags);
            event.post(CGEventTapLocation::HID);
        }
        Ok(())
    }

    fn type_text(&self, text: &str) -> Result<(), BackendError> {
        match text {
            "\n" => self.tap_named(KeyCode::RETURN),
            "\t" => self.tap_named(KeyCode::TAB),
            _ => type_unicode(text),
        }
    }

    fn window_at(&self, point: Point) -> Result<Option<WindowInfo>, BackendError> {
        let Some(list) = window_list() else {
            // An unknown owner could be Forge: the tools refuse it.
            return Ok(Some(WindowInfo {
                pid: None,
                title: String::new(),
            }));
        };
        for index in 0..list.len() {
            let Some(window) = list.get(index) else {
                continue;
            };
            let Some(bounds) = bounds_of(&window) else {
                continue;
            };
            if !bounds.contains(point) {
                continue;
            }
            let pid = number(&window, unsafe { kCGWindowOwnerPID }).map(|pid| pid as u32);
            let title = string(&window, unsafe { kCGWindowName }).unwrap_or_default();
            return Ok(Some(WindowInfo { pid, title }));
        }
        Ok(None)
    }

    fn focused_window(&self) -> Result<Option<WindowInfo>, BackendError> {
        Ok(focused_window())
    }
}

impl MacBackend {
    fn tap_named(&self, keycode: CGKeyCode) -> Result<(), BackendError> {
        for down in [true, false] {
            let event =
                CGEvent::new_keyboard_event(source()?, keycode, down).map_err(event_error)?;
            event.post(CGEventTapLocation::HID);
        }
        Ok(())
    }
}

fn pointer_point() -> Result<CGPoint, BackendError> {
    Ok(CGEvent::new(source()?).map_err(event_error)?.location())
}

fn type_unicode(text: &str) -> Result<(), BackendError> {
    for down in [true, false] {
        let event = CGEvent::new_keyboard_event(source()?, 0, down).map_err(event_error)?;
        event.set_string(text);
        event.post(CGEventTapLocation::HID);
    }
    Ok(())
}

/// The main display's image for `area` (in points), cropped to it.
fn capture_image(area: Rect) -> Result<(CGImage, f64), BackendError> {
    let display = CGDisplay::main();
    let bounds = display.bounds();
    let image = display.image().ok_or_else(|| {
        BackendError::Display(
            "the display returned no image; grant Forge Screen Recording permission and reopen \
             Forge"
                .into(),
        )
    })?;
    let scale = if bounds.size.width > 0.0 {
        image.width() as f64 / bounds.size.width
    } else {
        1.0
    };
    let crop = CGRect::new(
        &CGPoint::new(
            (f64::from(area.x) - bounds.origin.x) * scale,
            (f64::from(area.y) - bounds.origin.y) * scale,
        ),
        &CGSize::new(
            f64::from(area.width) * scale,
            f64::from(area.height) * scale,
        ),
    );
    let cropped = image
        .cropped(crop)
        .ok_or_else(|| BackendError::Display("the display's image could not be cropped".into()))?;
    Ok((cropped, scale))
}

/// How the captured image stores its colours (4 bytes per pixel).
fn layout_of(image: &CGImage) -> Result<RawLayout, BackendError> {
    if image.bits_per_component() != 8 || image.bits_per_pixel() != 32 {
        return Err(BackendError::Display(format!(
            "the display's image is {}-bit, not 32-bit RGBA",
            image.bits_per_pixel()
        )));
    }
    // SAFETY: image is live; CoreGraphics returns its bitmap-info word.
    let info = unsafe { CGImageGetBitmapInfo(image.as_ptr() as *const c_void) };
    let (red, green, blue) = channels(info & 0xf000 == kCGBitmapByteOrder32Little, info & 0x1f)
        .ok_or_else(|| {
            BackendError::Display(format!(
                "the display's image has an unknown pixel layout (0x{info:x})"
            ))
        })?;
    Ok(RawLayout {
        bytes_per_pixel: 4,
        stride: image.bytes_per_row(),
        red,
        green,
        blue,
    })
}

/// Where red, green and blue sit in a 32-bit pixel, from its byte order and
/// alpha mode; `None` for a layout CoreGraphics does not define.
fn channels(little: bool, alpha: u32) -> Option<(usize, usize, usize)> {
    let first = alpha == kCGImageAlphaPremultipliedFirst
        || alpha == kCGImageAlphaFirst
        || alpha == kCGImageAlphaNoneSkipFirst;
    let last = alpha == kCGImageAlphaPremultipliedLast
        || alpha == kCGImageAlphaLast
        || alpha == kCGImageAlphaNoneSkipLast;
    match (little, first, last) {
        // BGRX / BGRA.
        (true, true, _) => Some((2, 1, 0)),
        // XRGB / ARGB.
        (true, _, true) => Some((3, 2, 1)),
        // ARGB.
        (false, true, _) => Some((1, 2, 3)),
        // RGBA / RGBX.
        (false, _, true) => Some((0, 1, 2)),
        _ => None,
    }
}

fn flags_of(chord: &KeyChord) -> u64 {
    chord.modifiers.iter().fold(0, |flags, sym| {
        flags
            | match *sym {
                keysym::SHIFT_L => SHIFT,
                keysym::CONTROL_L => CONTROL,
                keysym::ALT_L => OPTION,
                keysym::SUPER_L => COMMAND,
                _ => 0,
            }
    })
}

fn lone_modifier(sym: u32) -> Option<(CGKeyCode, u64)> {
    Some(match sym {
        keysym::SHIFT_L => (KeyCode::SHIFT, SHIFT),
        keysym::CONTROL_L => (KeyCode::CONTROL, CONTROL),
        keysym::ALT_L => (KeyCode::OPTION, OPTION),
        keysym::SUPER_L => (KeyCode::COMMAND, COMMAND),
        _ => return None,
    })
}

/// Press and release a modifier key as the flags-changed events macOS apps
/// watch for, not as ordinary key presses.
fn tap_modifier(keycode: CGKeyCode, flag: u64) -> Result<(), BackendError> {
    for (down, flags) in [(true, flag), (false, 0)] {
        let event = CGEvent::new_keyboard_event(source()?, keycode, down).map_err(event_error)?;
        event.set_type(CGEventType::FlagsChanged);
        event.set_flags(core_graphics::event::CGEventFlags::from_bits_truncate(
            flags,
        ));
        event.post(CGEventTapLocation::HID);
    }
    Ok(())
}

/// The US-layout keycode for an X keysym, and whether Shift is needed.
fn code_for_sym(sym: u32) -> Option<(CGKeyCode, bool)> {
    Some(match sym {
        keysym::RETURN => (KeyCode::RETURN, false),
        keysym::TAB => (KeyCode::TAB, false),
        keysym::ESCAPE => (KeyCode::ESCAPE, false),
        keysym::BACKSPACE => (KeyCode::DELETE, false),
        keysym::DELETE => (KeyCode::FORWARD_DELETE, false),
        keysym::HOME => (KeyCode::HOME, false),
        keysym::END => (KeyCode::END, false),
        keysym::PAGE_UP => (KeyCode::PAGE_UP, false),
        keysym::PAGE_DOWN => (KeyCode::PAGE_DOWN, false),
        keysym::LEFT => (KeyCode::LEFT_ARROW, false),
        keysym::UP => (KeyCode::UP_ARROW, false),
        keysym::RIGHT => (KeyCode::RIGHT_ARROW, false),
        keysym::DOWN => (KeyCode::DOWN_ARROW, false),
        keysym::INSERT => (KeyCode::HELP, false),
        keysym::SPACE => (KeyCode::SPACE, false),
        sym if (keysym::F1..=keysym::F1 + 11).contains(&sym) => {
            const F: [CGKeyCode; 12] = [
                KeyCode::F1,
                KeyCode::F2,
                KeyCode::F3,
                KeyCode::F4,
                KeyCode::F5,
                KeyCode::F6,
                KeyCode::F7,
                KeyCode::F8,
                KeyCode::F9,
                KeyCode::F10,
                KeyCode::F11,
                KeyCode::F12,
            ];
            (F[(sym - keysym::F1) as usize], false)
        }
        sym if sym <= 0x7f => ascii_keycode(sym as u8)?,
        _ => return None,
    })
}

/// A printable US-layout character's keycode and shift state.
fn ascii_keycode(byte: u8) -> Option<(CGKeyCode, bool)> {
    let (code, shift) = match byte {
        b'a'..=b'z' => (letter(byte.to_ascii_uppercase()), false),
        b'A'..=b'Z' => (letter(byte), true),
        b'1' => (KeyCode::ANSI_1, false),
        b'2' => (KeyCode::ANSI_2, false),
        b'3' => (KeyCode::ANSI_3, false),
        b'4' => (KeyCode::ANSI_4, false),
        b'5' => (KeyCode::ANSI_5, false),
        b'6' => (KeyCode::ANSI_6, false),
        b'7' => (KeyCode::ANSI_7, false),
        b'8' => (KeyCode::ANSI_8, false),
        b'9' => (KeyCode::ANSI_9, false),
        b'0' => (KeyCode::ANSI_0, false),
        b'-' => (KeyCode::ANSI_MINUS, false),
        b'=' => (KeyCode::ANSI_EQUAL, false),
        b'[' => (KeyCode::ANSI_LEFT_BRACKET, false),
        b']' => (KeyCode::ANSI_RIGHT_BRACKET, false),
        b'\\' => (KeyCode::ANSI_BACKSLASH, false),
        b';' => (KeyCode::ANSI_SEMICOLON, false),
        b'\'' => (KeyCode::ANSI_QUOTE, false),
        b',' => (KeyCode::ANSI_COMMA, false),
        b'.' => (KeyCode::ANSI_PERIOD, false),
        b'/' => (KeyCode::ANSI_SLASH, false),
        b'`' => (KeyCode::ANSI_GRAVE, false),
        b'!' => (KeyCode::ANSI_1, true),
        b'@' => (KeyCode::ANSI_2, true),
        b'#' => (KeyCode::ANSI_3, true),
        b'$' => (KeyCode::ANSI_4, true),
        b'%' => (KeyCode::ANSI_5, true),
        b'^' => (KeyCode::ANSI_6, true),
        b'&' => (KeyCode::ANSI_7, true),
        b'*' => (KeyCode::ANSI_8, true),
        b'(' => (KeyCode::ANSI_9, true),
        b')' => (KeyCode::ANSI_0, true),
        b'_' => (KeyCode::ANSI_MINUS, true),
        b'+' => (KeyCode::ANSI_EQUAL, true),
        b'{' => (KeyCode::ANSI_LEFT_BRACKET, true),
        b'}' => (KeyCode::ANSI_RIGHT_BRACKET, true),
        b'|' => (KeyCode::ANSI_BACKSLASH, true),
        b':' => (KeyCode::ANSI_SEMICOLON, true),
        b'"' => (KeyCode::ANSI_QUOTE, true),
        b'<' => (KeyCode::ANSI_COMMA, true),
        b'>' => (KeyCode::ANSI_PERIOD, true),
        b'?' => (KeyCode::ANSI_SLASH, true),
        b'~' => (KeyCode::ANSI_GRAVE, true),
        _ => return None,
    };
    Some((code, shift))
}

fn letter(upper: u8) -> CGKeyCode {
    match upper {
        b'A' => KeyCode::ANSI_A,
        b'B' => KeyCode::ANSI_B,
        b'C' => KeyCode::ANSI_C,
        b'D' => KeyCode::ANSI_D,
        b'E' => KeyCode::ANSI_E,
        b'F' => KeyCode::ANSI_F,
        b'G' => KeyCode::ANSI_G,
        b'H' => KeyCode::ANSI_H,
        b'I' => KeyCode::ANSI_I,
        b'J' => KeyCode::ANSI_J,
        b'K' => KeyCode::ANSI_K,
        b'L' => KeyCode::ANSI_L,
        b'M' => KeyCode::ANSI_M,
        b'N' => KeyCode::ANSI_N,
        b'O' => KeyCode::ANSI_O,
        b'P' => KeyCode::ANSI_P,
        b'Q' => KeyCode::ANSI_Q,
        b'R' => KeyCode::ANSI_R,
        b'S' => KeyCode::ANSI_S,
        b'T' => KeyCode::ANSI_T,
        b'U' => KeyCode::ANSI_U,
        b'V' => KeyCode::ANSI_V,
        b'W' => KeyCode::ANSI_W,
        b'X' => KeyCode::ANSI_X,
        b'Y' => KeyCode::ANSI_Y,
        b'Z' => KeyCode::ANSI_Z,
        _ => KeyCode::ANSI_A,
    }
}

fn char_of_sym(sym: u32) -> Option<char> {
    let code = match sym {
        // The Unicode keysym range.
        0x0100_0000..=0x0110_ffff => sym - 0x0100_0000,
        _ => sym,
    };
    char::from_u32(code)
}

fn window_list() -> Option<CFArray<CFDictionary<CFString, CFType>>> {
    let list = CGDisplay::window_list_info(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        None,
    )?;
    Some(unsafe {
        CFArray::wrap_under_get_rule(
            list.as_concrete_TypeRef() as core_foundation::array::CFArrayRef
        )
    })
}

fn number(dict: &CFDictionary<CFString, CFType>, key: CFStringRef) -> Option<i64> {
    let key = unsafe { CFString::wrap_under_get_rule(key) };
    dict.find(&key)?.downcast::<CFNumber>()?.to_i64()
}

fn string(dict: &CFDictionary<CFString, CFType>, key: CFStringRef) -> Option<String> {
    let key = unsafe { CFString::wrap_under_get_rule(key) };
    Some(dict.find(&key)?.downcast::<CFString>()?.to_string())
}

fn bounds_of(dict: &CFDictionary<CFString, CFType>) -> Option<Rect> {
    let key = unsafe { CFString::wrap_under_get_rule(kCGWindowBounds) };
    let raw = dict.find(&key)?.downcast::<CFDictionary>()?;
    let bounds: CFDictionary<CFString, CFNumber> =
        unsafe { CFDictionary::wrap_under_get_rule(raw.as_concrete_TypeRef()) };
    let value = |name: &str| bounds.find(CFString::new(name))?.to_f64();
    Some(Rect {
        x: value("X")?.round() as i32,
        y: value("Y")?.round() as i32,
        width: value("Width")?.round().max(0.0) as u32,
        height: value("Height")?.round().max(0.0) as u32,
    })
}

/// The focused window, from the Accessibility API.
fn focused_window() -> Option<WindowInfo> {
    let system = AxElement::new(unsafe { AXUIElementCreateSystemWide() })?;
    let app = system.copy("AXFocusedApplication")?;
    let pid = app.pid();
    match app.copy("AXFocusedWindow") {
        Some(window) => Some(WindowInfo {
            pid: window.pid().or(pid),
            title: window.title().unwrap_or_default(),
        }),
        None => pid.map(|pid| WindowInfo {
            pid: Some(pid),
            title: String::new(),
        }),
    }
}

/// An owned `AXUIElementRef`, released on drop.
struct AxElement(*const c_void);

impl AxElement {
    fn new(raw: *const c_void) -> Option<Self> {
        (!raw.is_null()).then_some(Self(raw))
    }

    /// The attribute as another element, which must be released.
    fn copy(&self, attribute: &str) -> Option<Self> {
        let name = CFString::new(attribute);
        let mut value: *const c_void = std::ptr::null();
        // SAFETY: self.0 is a live element; the output is a copy-rule value.
        let status = unsafe {
            AXUIElementCopyAttributeValue(
                self.0,
                name.as_concrete_TypeRef() as *const c_void,
                &mut value,
            )
        };
        (status == 0)
            .then_some(Self(value))
            .filter(|_| !value.is_null())
    }

    fn pid(&self) -> Option<u32> {
        let mut pid: i32 = 0;
        // SAFETY: self.0 is a live element and pid points at owned storage.
        let status = unsafe { AXUIElementGetPid(self.0, &mut pid) };
        (status == 0).then_some(pid as u32)
    }

    fn title(&self) -> Option<String> {
        let name = CFString::new("AXTitle");
        let mut value: *const c_void = std::ptr::null();
        // SAFETY: as in `copy`; a copy-rule CFString comes back.
        let status = unsafe {
            AXUIElementCopyAttributeValue(
                self.0,
                name.as_concrete_TypeRef() as *const c_void,
                &mut value,
            )
        };
        if status != 0 || value.is_null() {
            return None;
        }
        let value = unsafe { CFString::wrap_under_create_rule(value as CFStringRef) };
        Some(value.to_string())
    }
}

impl Drop for AxElement {
    fn drop(&mut self) {
        // SAFETY: this element was created or copied by us and is not used after.
        unsafe { CFRelease(self.0) };
    }
}

type AxElementRef = *const c_void;
type CFTypeRef = *const c_void;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGImageGetBitmapInfo(image: *const c_void) -> u32;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: CFTypeRef) -> bool;
    fn AXUIElementCreateSystemWide() -> AxElementRef;
    fn AXUIElementCopyAttributeValue(
        element: AxElementRef,
        attribute: CFTypeRef,
        value: *mut CFTypeRef,
    ) -> i32;
    fn AXUIElementGetPid(element: AxElementRef, pid: *mut i32) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn characters_map_to_us_keycodes_and_shift() {
        assert_eq!(ascii_keycode(b'a'), Some((KeyCode::ANSI_A, false)));
        assert_eq!(ascii_keycode(b'A'), Some((KeyCode::ANSI_A, true)));
        assert_eq!(ascii_keycode(b'1'), Some((KeyCode::ANSI_1, false)));
        assert_eq!(ascii_keycode(b'!'), Some((KeyCode::ANSI_1, true)));
        assert_eq!(ascii_keycode(b'?'), Some((KeyCode::ANSI_SLASH, true)));
        assert_eq!(ascii_keycode(b' '), None, "Space is a named key");
    }

    #[test]
    fn named_keys_and_modifiers_take_their_mac_codes() {
        assert_eq!(code_for_sym(keysym::RETURN), Some((KeyCode::RETURN, false)));
        assert_eq!(code_for_sym(keysym::F1 + 4), Some((KeyCode::F5, false)));
        assert_eq!(
            lone_modifier(keysym::SUPER_L),
            Some((KeyCode::COMMAND, COMMAND))
        );
        let chord = KeyChord::parse("cmd+shift+t").unwrap();
        assert_eq!(flags_of(&chord), COMMAND | SHIFT);
    }

    #[test]
    fn unicode_keysyms_round_trip_to_characters() {
        assert_eq!(char_of_sym(keysym::SPACE), Some(' '));
        assert_eq!(char_of_sym(0x0100_20ac), Some('€'));
    }

    /// With both permissions granted, the backend captures, scales and looks
    /// up the window under the pointer.
    #[test]
    fn a_permitted_machine_captures_and_finds_windows() {
        let Ok(backend) = connect() else {
            return;
        };
        let area = Rect {
            x: 0,
            y: 0,
            width: 64,
            height: 48,
        };
        let frame = backend.capture(area).unwrap();
        assert!(frame.width >= 64 && frame.height >= 48);
        assert_eq!(frame.rgba.len(), (frame.width * frame.height * 4) as usize);
        let scaling = Scaling::fit(
            area,
            crate::scale::MAX_SHOT_WIDTH,
            crate::scale::MAX_SHOT_HEIGHT,
        );
        let shot = backend.capture_scaled(area, &scaling).unwrap();
        assert_eq!((shot.width, shot.height), (64, 48), "never scaled up");
        assert!(backend.window_at(backend.pointer().unwrap()).is_ok());
        assert!(backend.focused_window().is_ok());
    }

    /// With Screen Recording granted, the real capture has a layout the
    /// backend can read; without it the test has nothing to check.
    #[test]
    fn a_real_capture_has_a_known_layout() {
        let Some(image) = CGDisplay::main().image() else {
            return;
        };
        let layout = layout_of(&image).expect("a known pixel layout");
        assert_eq!(layout.bytes_per_pixel, 4);
        assert_eq!(layout.stride, image.bytes_per_row());
        assert!(layout.red < 4 && layout.green < 4 && layout.blue < 4);

        // The screenshot's crop covers the area at the display's own scale.
        let area = Rect {
            x: 0,
            y: 0,
            width: 40,
            height: 30,
        };
        if let Ok((cropped, scale)) = capture_image(area) {
            assert_eq!(cropped.width(), (40.0 * scale).round() as usize);
            assert_eq!(cropped.height(), (30.0 * scale).round() as usize);
        }
    }

    #[test]
    fn the_display_layout_names_the_right_channels() {
        assert_eq!(
            channels(true, kCGImageAlphaPremultipliedFirst),
            Some((2, 1, 0)),
            "the usual capture: BGRA"
        );
        assert_eq!(channels(true, kCGImageAlphaNoneSkipFirst), Some((2, 1, 0)));
        assert_eq!(
            channels(true, kCGImageAlphaPremultipliedLast),
            Some((3, 2, 1))
        );
        assert_eq!(
            channels(false, kCGImageAlphaPremultipliedLast),
            Some((0, 1, 2))
        );
        assert_eq!(channels(false, kCGImageAlphaFirst), Some((1, 2, 3)));
        assert_eq!(channels(true, 0), None, "an unknown layout is refused");
    }
}
