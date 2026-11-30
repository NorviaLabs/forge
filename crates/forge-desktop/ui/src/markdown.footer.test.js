import test from "node:test";
import assert from "node:assert/strict";
import { isModelFooter } from "./markdown.js";

test("a provider/model line with an effort is a footer", () => {
  assert.equal(isModelFooter("opencode_go/deepseek-v4.1-flash · low"), true);
  assert.equal(isModelFooter("anthropic/claude-opus-5"), true);
  assert.equal(isModelFooter("  opencode_go/deepseek-v4.1-flash · high  "), true);
});

test("ordinary prose and paths are not footers", () => {
  for (const text of ["and/or", "see src/main.rs", "opencode_go/deepseek-v4.1-flash · low today", "file/one\ntwo"]) {
    assert.equal(isModelFooter(text), false, text);
  }
});
