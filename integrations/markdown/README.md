# Markdown ecosystem integration

This directory is the review boundary for proposing Marksheet's native visual
grid as an opt-in Markdown extension.

[`visual-grid-vectors.json`](visual-grid-vectors.json) is the portable contract
for source-form recognition and aligned cell decoding. The Rust reference test
loads the same file, so a downstream parser plugin can reuse the vectors without
transcribing examples from prose.

The local packages demonstrate the same contract at three layers:

- [`visual-grid`](visual-grid/) is the bounded, parser-independent decoder;
- [`markdown-it-visual-grid`](markdown-it-visual-grid/) integrates it with
  markdown-it; and
- [`marked-visual-grid`](marked-visual-grid/) integrates it with Marked.

From this directory, `npm ci && npm test` runs the shared decoder contract and
both adapter suites. Each adapter consumes the same decoder package and also
checks every portable vector through its own block-tokenization surface.

The proposed Markdown rendering is a body-only HTML table. Marksheet aligned
grids have no header separator and their first row is ordinary data. A plugin
must not silently invent `<th>` semantics. It should preserve decoded text and
escape it for HTML; interpreting Marksheet formulas or scalar types is outside
a Markdown parser's role.

An upstream pull request should:

- expose the feature behind an explicit option/plugin;
- keep ordinary GFM table behavior unchanged;
- use the shared valid, ambiguous, and invalid vectors;
- document that whitespace-qualified `│` is structural while `a│b` is text;
- reject ragged rows instead of padding or truncating them;
- keep JSON whole-cell transport consistent with Marksheet;
- include accessible table markup and hostile-input bounds; and
- disclose Marksheet's Draft 0.1 status and any AI/oppositional review required
  by the target project's contribution policy.

No external repository is modified from this directory. Each upstream patch
should be developed and reviewed independently once its maintainers agree that
the extension belongs in their ecosystem.
