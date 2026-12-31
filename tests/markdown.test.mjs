import assert from "node:assert/strict";
import test from "node:test";
import { renderMarkdown } from "../src/markdown.ts";

test("a saved reply with links renders the labels and escapes the actual destinations", () => {
  const reply = "Read [**the guide**](https://example.org/docs?a=1&b=2) or [the `FAQ`](http://example.org/faq).";
  assert.equal(renderMarkdown(reply),
    '<p>Read <a href="https://example.org/docs?a=1&amp;b=2" target="_blank" rel="noopener noreferrer"><strong>the guide</strong></a>' +
    ' or <a href="http://example.org/faq" target="_blank" rel="noopener noreferrer">the <code class="inline">FAQ</code></a>.</p>');
});

test("a web-looking label never makes a non-web destination clickable", () => {
  assert.equal(renderMarkdown("[https://example.org](file:///local) and [<notes>](#notes)"),
    "<p>https://example.org and &lt;notes&gt;</p>");
});

test("a long reference list keeps the final answer and leaves code literal", () => {
  const list = "- [source](https://example.org)\n".repeat(1000);
  const html = renderMarkdown(`${list}\nEnd: \`[literal](https://example.org)\``);
  assert.equal(html.match(/<a /g)?.length, 1000);
  assert.ok(html.endsWith('<p>End: <code class="inline">[literal](https://example.org)</code></p>'));
});
