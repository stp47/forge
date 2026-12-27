# pulldown-latex for Forge

A streaming LaTeX math parser and MathML writer for Forge. This workspace
crate is maintained as a fork of [pulldown-latex 0.8.0](https://crates.io/crates/pulldown-latex/0.8.0)
and distributed under the MIT license. See the [original license](LICENSE).

`Parser` yields events on demand. The writer tracks open groups and pending
operands on a stack. Both stages operate without a document tree.

## Render a formula

Pass the formula body without Markdown delimiters. The default configuration
produces inline, native MathML.

```rust
use pulldown_latex::{mathml::write_mathml_strict, Parser, RenderConfig, Storage};

fn main() -> std::io::Result<()> {
    let storage = Storage::new();
    let parser = Parser::new(r"\boxed{\frac{a}{b}}", &storage);
    let mut output = Vec::new();

    write_mathml_strict(&mut output, parser, RenderConfig::default())?;
    assert!(String::from_utf8_lossy(&output).contains("<menclose"));
    Ok(())
}
```

Use `write_mathml_strict` for application output. On error, discard the
entire buffer because the writer may have emitted a partial formula.
For diagnostics, `write_mathml` and `push_mathml` can include parser errors
as `<merror>` elements.

## Browser compatibility

Forge sets `RenderConfig::compatibility` to `compat::Compatibility::WEB`.
This enables targeted adjustments for enclosures, accents, operators,
delimiters, spacing and tables. Each adjustment can be disabled independently.
Forge supplies the [matching styles](../../crates/client/web/app.css).
Rendering requires no browser detection or second pass.

## Limits and reuse

The parser limits argument recursion and macro expansion depth to 64 levels
each. Cumulative macro expansion data is limited to 1 MiB per formula.
When reusing `Storage`, call `reset()` after consuming the parser and dropping
all borrowed events.

The Forge client separately limits input to 4,096 UTF-8 bytes and output to
256 KiB per formula. It shows the escaped source if rendering fails.

## Verification

From the Forge workspace root, run `cargo test --locked -p pulldown-latex -p forge-client`.
The [MathML visual checks](../../docs/build.md#mathml-visual-checks) cover Chromium, Firefox and WebKit.
