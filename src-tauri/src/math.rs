//! LaTeX math rendering to MathML Core via `pulldown-latex`.
//!
//! Security boundary: documents are untrusted and rendered inside a Tauri
//! webview (and exported to standalone HTML with no CSP). `pulldown-latex`'s
//! built-in `Err` and `annotation` paths write strings unescaped, so we:
//!   1. collect the `Parser` stream first and only call `push_mathml` when
//!      every event succeeded (feeding `Infallible` errors so the `Err` arm is
//!      unreachable),
//!   2. leave `annotation: None`,
//!   3. wrap parsing and rendering in `catch_unwind` so malformed or
//!      adversarial input can never crash the app, falling back to escaped raw
//!      LaTeX source.

use crate::util::html_escape;
use pulldown_latex::config::DisplayMode;
use pulldown_latex::event::{Dimension, DimensionUnit, Visual};
use pulldown_latex::{Event, Parser, RenderConfig, Storage, push_mathml};
use std::convert::Infallible;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Default `<mfrac linethickness>` for `\frac` (which otherwise leaves the
/// attribute unset and delegates to the font's `FractionRuleThickness`).
/// Latin Modern Math's OpenType MATH table sets `FractionRuleThickness` to
/// `0.04em`, which falls below 1 px at standard desktop font sizes and gets
/// floored to 0 px (invisible) by WebKitGTK — including inside table cells
/// (0.844em). `0.08em` stays >= 1 px at 100% zoom in both prose and tables
/// while leaving explicit-thickness fractions (like `\binom` at `0em`) alone.
const DEFAULT_FRAC_THICKNESS: Dimension = Dimension {
    value: 0.08,
    unit: DimensionUnit::Em,
};

/// Convert a LaTeX math expression to MathML Core markup, or `None` if it
/// fails to parse (or is empty).
fn to_mathml(tex: &str, display_mode: DisplayMode) -> Option<String> {
    let trimmed = tex.trim();
    if trimmed.is_empty() {
        return None;
    }

    catch_unwind(AssertUnwindSafe(|| {
        let storage = Storage::new();
        let events: Vec<_> = Parser::new(trimmed, &storage)
            .map(|ev| {
                ev.map(|e| match e {
                    Event::Visual(Visual::Fraction(None)) => {
                        Event::Visual(Visual::Fraction(Some(DEFAULT_FRAC_THICKNESS)))
                    }
                    other => other,
                })
            })
            .collect::<Result<Vec<_>, _>>()
            .ok()?;

        let mut mathml = String::new();
        let config = RenderConfig {
            display_mode,
            annotation: None,
            ..RenderConfig::default()
        };
        push_mathml(
            &mut mathml,
            events.into_iter().map(Ok::<_, Infallible>),
            config,
        )
        .ok()?;
        Some(mathml)
    }))
    .ok()
    .flatten()
}

/// Render an inline math span (`$...$`).
///
/// Always emits a phrasing-level `<span>` so it is valid inside `<p>`, table
/// cells, headings, list items, etc. On parse failure it falls back to the
/// escaped source text with `$` delimiters so partial expressions mid-edit
/// stay legible instead of dumping a verbose `<merror>` box.
pub fn render_inline(tex: &str) -> String {
    match to_mathml(tex, DisplayMode::Inline) {
        Some(mathml) => format!("<span class=\"md-math md-math-inline\">{mathml}</span>"),
        None => format!(
            "<span class=\"md-math md-math-inline md-math-error\">${}$</span>",
            html_escape(tex)
        ),
    }
}

/// Render a display math span (`$$...$$`) that may appear inside a paragraph.
///
/// Emits a `<span>` (styled `display: block` in CSS) rather than a `<div>`:
/// `pulldown-cmark` wraps `Event::DisplayMath` inside `<p>...</p>`, and a
/// `<div>` inside `<p>` would implicitly close the paragraph in HTML5.
pub fn render_display_inline(tex: &str) -> String {
    match to_mathml(tex, DisplayMode::Block) {
        Some(mathml) => format!("<span class=\"md-math md-math-display\">{mathml}</span>"),
        None => format!(
            "<span class=\"md-math md-math-display md-math-error\">$${}$$</span>",
            html_escape(tex)
        ),
    }
}

/// Render a standalone fenced ` ```math ` block at block level, carrying the
/// optional `data-source-line` attribute from the caller.
pub fn render_display_block(tex: &str, data_line: &str) -> String {
    match to_mathml(tex, DisplayMode::Block) {
        Some(mathml) => {
            format!("<div class=\"md-math md-math-display\"{data_line}>{mathml}</div>\n")
        }
        None => format!(
            "<div class=\"md-math md-math-display md-math-error\"{data_line}><pre><code>{}</code></pre></div>\n",
            html_escape(tex)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_issue_one_formulas() {
        for tex in [
            r"f(n) = h(n)",
            r"f(n) = g(n)",
            r"f(n) = g(n) + h(n)",
            r"f(n) = g(n) + W \cdot h(n), \quad (W > 1)",
        ] {
            let out = render_inline(tex);
            assert!(out.contains("<math display=\"inline\">"), "got: {out}");
            assert!(!out.contains("md-math-error"), "failed on {tex}: {out}");
        }
    }

    #[test]
    fn renders_display_math_structures() {
        for tex in [
            r"\frac{-b \pm \sqrt{b^2 - 4ac}}{2a}",
            r"\sum_{i=1}^{n} i = \frac{n(n+1)}{2}",
            r"\int_0^\infty e^{-x^2}\,dx = \frac{\sqrt{\pi}}{2}",
            r"\begin{pmatrix} a & b \\ c & d \end{pmatrix}",
            r"f(x) = \begin{cases} x^2 & x \ge 0 \\ -x & x < 0 \end{cases}",
            r"\mathcal{O}(n \log n) \in \mathbb{R}",
        ] {
            let out = render_display_inline(tex);
            assert!(out.contains("<math display=\"block\">"), "got: {out}");
            assert!(!out.contains("md-math-error"), "failed on {tex}: {out}");
        }
    }

    #[test]
    fn invalid_latex_falls_back_escaped_without_merror() {
        let out = render_inline(r"\frac{1");
        assert!(out.contains("md-math-error"), "got: {out}");
        assert!(!out.contains("<merror"), "got: {out}");
        assert!(out.contains(r"$\frac{1$"), "got: {out}");
    }

    #[test]
    fn hostile_payload_in_error_is_escaped() {
        let payload = r"\bad</mtext></merror></math><img src=x onerror=alert(1)>";
        let out = render_inline(payload);
        assert!(out.contains("md-math-error"), "got: {out}");
        assert!(!out.contains("<img"), "XSS leaked: {out}");
        assert!(!out.contains("<merror"), "merror leaked: {out}");
        assert!(out.contains("&lt;img"), "got: {out}");
    }

    #[test]
    fn hostile_payload_in_text_command_is_escaped() {
        let out = render_inline(r"\text{<script>alert(1)</script>}");
        assert!(!out.contains("<script"), "XSS leaked: {out}");
        assert!(out.contains("&lt;script&gt;"), "got: {out}");
    }

    #[test]
    fn macro_recursion_bomb_falls_back_safely() {
        let out = render_inline(r"\def\a{\a\a}\a");
        assert!(out.contains("md-math-error"), "got: {out}");
        assert!(!out.contains("<merror"), "got: {out}");
    }

    #[test]
    fn default_frac_sets_visible_linethickness_while_binom_stays_barless() {
        let frac = render_inline(r"\frac{a}{b}");
        assert!(frac.contains("linethickness=\"0.08em\""), "got: {frac}");

        let binom = render_inline(r"\binom{n}{k}");
        assert!(binom.contains("linethickness=\"0em\""), "got: {binom}");
    }

    #[test]
    fn empty_or_whitespace_falls_back_cleanly() {
        let out = render_display_inline("   ");
        assert!(out.contains("md-math-error"), "got: {out}");
    }
}
