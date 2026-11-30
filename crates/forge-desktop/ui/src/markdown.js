// Model output is untrusted. Markdown is rendered with raw HTML off, with
// links, autolinks and images disabled (they render as text: the webview
// never navigates or loads from model content), and the result passes
// through DOMPurify once more before the single raw-HTML insertion in
// Markdown.svelte.
import MarkdownIt from "markdown-it";
import DOMPurify from "dompurify";

const md = new MarkdownIt({ html: false, linkify: false, typographer: false });
md.disable(["link", "image", "autolink"]);

// A whole paragraph of `provider/model` and an optional `· effort` is the
// model footer a reply ends with. It is styled small and muted so it reads as
// metadata, not prose. Matching is strict: one short line, no spaces around the
// slash, nothing else in the paragraph, and a digit in the model id so prose
// like `and/or` never matches.
const FOOTER = /^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]*\d[A-Za-z0-9_.-]*(?: · [A-Za-z0-9_.-]+)?$/;

export function isModelFooter(text) {
  return FOOTER.test(text.trim());
}

md.core.ruler.push("model_footer", (state) => {
  state.tokens.forEach((token, index) => {
    if (token.type !== "inline" || !isModelFooter(token.content)) return;
    const open = state.tokens[index - 1];
    if (open?.type === "paragraph_open") open.attrJoin("class", "model-footer");
  });
});

const PURIFY = {
  FORBID_TAGS: ["style", "script", "iframe", "frame", "object", "embed", "form", "img", "svg", "math", "link", "meta", "base"],
  FORBID_ATTR: ["style", "href", "src", "srcset", "action", "formaction"],
  ALLOW_DATA_ATTR: false,
};

export function renderMarkdown(text) {
  return DOMPurify.sanitize(md.render(text ?? ""), PURIFY);
}
