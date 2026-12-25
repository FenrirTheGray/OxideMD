use crate::highlight::Highlighter;
use crate::util::{html_escape, html_escape_attr};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// How an image `src` should reach the rendered HTML.
///
/// - `AssetPath` — a real local file. Emitted as `data-oxide-src` so the
///   frontend rewrites it via `convertFileSrc` to an asset:// URL rather
///   than inlining the bytes as base64.
/// - `Passthrough` — a `data:` URI (or an unresolvable relative ref).
///   Self-contained, makes no network request, so it goes straight into
///   `src`.
/// - `RemoteGated` — an `http(s)` / protocol-relative URL. Loading it
///   hits the network on render, leaking the reader's IP to an arbitrary
///   host — a tracking-pixel vector in untrusted documents. Emitted as
///   `data-oxide-remote-src` with no live `src`; the frontend promotes it
///   to `src` only when the user has opted into remote images.
#[derive(Debug, PartialEq, Eq)]
pub enum ResolvedImage {
    AssetPath(String),
    Passthrough(String),
    RemoteGated(String),
}

static HIGHLIGHTER: OnceLock<Highlighter> = OnceLock::new();

/// Force the lazy highlighter into existence. Called from a background
/// thread at app startup so the first document with a code block doesn't
/// pay the syntect definition-loading cost (easily 100ms+ on weak
/// hardware) at render time. `get_or_init` makes a render that arrives
/// mid-warm simply block until the same init finishes — never a double
/// load.
pub fn warm_highlighter() {
    HIGHLIGHTER.get_or_init(Highlighter::new);
}

/// Whether a single newline inside a paragraph (a CommonMark "soft
/// break") is rendered as a `<br>` rather than a space. Mirrors the
/// `preserve_line_breaks` config field; seeded at startup by `lib.rs`
/// and updated by `save_config_cmd`, so the live preview and reopened
/// files pick up a change without a restart.
pub static PRESERVE_LINE_BREAKS: AtomicBool = AtomicBool::new(false);

/// Whether a table cell's text is short enough that it should never wrap.
///
/// Auto table layout distributes a width shortfall across every column in
/// proportion to its content, so a narrow "Status" column holding `Pass ✅`
/// gets squeezed and breaks after `Pass` even though there is nothing to
/// gain. CSS can't select cells by content length, so the decision is made
/// here and carried as a `nowrap` class. Cell-level rather than
/// column-level: no lookahead needed, and one long cell in an otherwise
/// short column simply wraps on its own.
///
/// Counted in `char`s, not bytes — `✅️` alone is six bytes.
///
/// ponytail: plain length heuristic, no config knob. Promote it to a
/// setting only if someone reports a table it gets wrong.
fn is_short_cell(text: &str) -> bool {
    text.trim().chars().count() <= 16
}

pub fn render(source: &str, base_dir: Option<&Path>) -> String {
    render_with(
        source,
        base_dir,
        PRESERVE_LINE_BREAKS.load(Ordering::Relaxed),
    )
}

/// Core renderer. Split from `render` so tests can pass the soft-break
/// mode explicitly instead of racing on the global atomic.
fn render_with(source: &str, base_dir: Option<&Path>, preserve_line_breaks: bool) -> String {
    let highlighter = HIGHLIGHTER.get_or_init(Highlighter::new);

    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_SMART_PUNCTUATION
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_HEADING_ATTRIBUTES
        | Options::ENABLE_MATH;

    let parser = Parser::new_ext(source, options);

    // Source-line map (D9): byte offset -> 1-based line, so each top-level
    // rendered block can carry `data-source-line` for editor↔preview scroll
    // sync. Only depth-0 blocks are annotated; `block_depth` (below) tracks
    // nesting so a paragraph inside a list/quote isn't tagged as top-level.
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(source.match_indices('\n').map(|(i, _)| i + 1))
        .collect();
    let line_of = |off: usize| -> usize {
        match line_starts.binary_search(&off) {
            Ok(i) => i + 1,
            Err(i) => i.max(1),
        }
    };
    let data_line = |depth: usize, line: usize| -> String {
        if depth == 0 {
            format!(" data-source-line=\"{line}\"")
        } else {
            String::new()
        }
    };

    let mut html = String::new();
    let mut used_heading_ids: HashSet<String> = HashSet::new();
    // Block nesting depth and the source line captured at the start of a
    // heading / code block (their tags are emitted at End via split_off).
    let mut block_depth: usize = 0;
    let mut heading_src_line: usize = 0;
    let mut code_src_line: usize = 0;

    // State
    let mut in_code_block = false;
    let mut code_lang = String::new();
    let mut code_buf = String::new();
    let mut table_alignments: Vec<Alignment> = Vec::new();
    let mut col_index: usize = 0;
    let mut in_table_head = false;
    // Table-cell state. `cell_start` is the offset into `html` where the
    // cell's inline content begins (split_off at cell end, same trick as
    // headings below); `cell_text_buf` collects the cell's plain text so
    // the width heuristic measures what the reader sees, not the markup.
    let mut cell_start: usize = 0;
    let mut cell_style: &str = "";
    let mut cell_text_buf = String::new();
    let mut in_table_cell = false;
    // Heading state:
    //   `heading_start` is the offset into `html` where the heading's
    //   inline content begins. When the heading ends we `split_off` at
    //   that offset so all the inline span tags that accumulated (e.g.
    //   <em>, <strong>, <a>) end up wrapped inside <hN>...</hN> instead
    //   of leaking before it.
    //   `heading_slug_buf` collects the raw plain-text of the heading
    //   for use in slug/ID generation so that slugs don't contain HTML
    //   entities like "amp" (from the escaped "&").
    let mut heading_start: usize = 0;
    let mut heading_slug_buf = String::new();
    let mut current_heading: Option<HeadingLevel> = None;
    // An explicit `{#id}` heading attribute, if the source supplied one.
    // When present it overrides the auto-generated slug for the heading's
    // `id`, but still flows through `used_heading_ids` so a later collision
    // (with another explicit id or an auto-slug) gets disambiguated.
    let mut heading_explicit_id: Option<String> = None;
    let mut in_image: Option<(String, String)> = None; // (src, title)
    let mut image_alt_buf = String::new();
    // Footnotes. Definitions are numbered by encounter order: the label
    // (`[^foo]`) is the lookup key, the `usize` its display number. A
    // reference or a definition — whichever the parser emits first —
    // claims the next number. A definition's inner events (paragraphs,
    // spans) render into `html` like any other block; at the definition's
    // end we `split_off` that content — same idiom as headings — and
    // stash it in `footnote_defs`, which flushes into a
    // `<section class="footnotes">` after the loop.
    let mut footnote_numbers: HashMap<String, usize> = HashMap::new();
    let mut footnote_defs: Vec<(usize, String)> = Vec::new();
    // While inside a definition: (its number, the `html` offset its body
    // started at).
    let mut footnote_def: Option<(usize, usize)> = None;
    // Labels that already have a definition, and whether the definition
    // currently being rendered is a duplicate of one. A second definition
    // of the same label would emit a second element with the same
    // `id="fnN"` — invalid HTML, and the duplicate unreachable. Definitions
    // are keyed by label and the first one wins, so duplicates are rendered
    // and then dropped at their End.
    let mut footnote_def_seen: HashSet<String> = HashSet::new();
    let mut footnote_def_duplicate = false;
    // The document's own HTML (see raw_html.rs). A block of it arrives one
    // line per event, so it is collected and filtered whole: a tag may span
    // lines. `open_html` is the inline elements it has opened and not closed.
    let mut html_block: Option<String> = None;
    let mut open_html: Vec<&'static str> = Vec::new();
    let image_attrs = |src: &str| image_src_attrs(src, base_dir);

    // Collected first: an inline checkbox is three text events in a row, so
    // the text arm has to see the two after it. `skip` passes over them.
    let events: Vec<(Event, Range<usize>)> = parser.into_offset_iter().collect();
    let mut skip = 0usize;
    let mut item_depth = 0usize;
    for (i, (event, range)) in events.iter().cloned().enumerate() {
        if skip > 0 {
            skip -= 1;
            continue;
        }
        // An inline element the document left open ends with its block.
        // Before the match, because a heading or a cell splits its content
        // back off `html` and the closing tags belong inside it.
        if matches!(
            event,
            Event::End(
                TagEnd::Paragraph
                    | TagEnd::Heading(_)
                    | TagEnd::Item
                    | TagEnd::TableCell
                    | TagEnd::BlockQuote(_)
                    | TagEnd::FootnoteDefinition
            )
        ) {
            crate::raw_html::close_all(&mut open_html, &mut html);
        }
        match event {
            // ── Blocks ──────────────────────────────────────────────────────
            Event::Start(Tag::Heading { level, id, .. }) => {
                current_heading = Some(level);
                heading_start = html.len();
                heading_slug_buf.clear();
                heading_src_line = line_of(range.start);
                // An explicit `{#id}` attribute, when present, becomes the
                // heading's `id` instead of the auto-generated slug.
                //
                // Security: pulldown-cmark's `{#id}` accepts any character
                // except whitespace and `}` — including `"` — and the value
                // is interpolated into the tag below. Unfiltered, a `"`
                // would break out of the attribute and inject a live one
                // (e.g. `{#a"onmouseover="alert(1)}`). Keep only HTML-safe
                // id characters; if nothing survives, fall back to the slug.
                heading_explicit_id = id.and_then(|s| {
                    let safe: String = s
                        .chars()
                        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                        .collect();
                    if safe.is_empty() { None } else { Some(safe) }
                });
            }
            Event::End(TagEnd::Heading(level)) => {
                let tag = match level {
                    HeadingLevel::H1 => "h1",
                    HeadingLevel::H2 => "h2",
                    HeadingLevel::H3 => "h3",
                    HeadingLevel::H4 => "h4",
                    HeadingLevel::H5 => "h5",
                    HeadingLevel::H6 => "h6",
                };
                let content = html.split_off(heading_start);
                // An explicit `{#id}` wins over the slug, but still runs
                // through `used_heading_ids` so a later collision (with
                // another explicit id or an auto-slug) is disambiguated.
                let base = heading_explicit_id
                    .take()
                    .unwrap_or_else(|| slugify(&heading_slug_buf));
                // Probe forward for a free id rather than tracking a per-base
                // counter: a counter's `base-N` can itself collide with a
                // real slug already in use (e.g. "step-1" from "# Step 1"
                // versus the 2nd "# Step"), handing two headings the same id.
                let id = if used_heading_ids.insert(base.clone()) {
                    base
                } else {
                    let mut n = 1;
                    loop {
                        let candidate = format!("{}-{}", base, n);
                        if used_heading_ids.insert(candidate.clone()) {
                            break candidate;
                        }
                        n += 1;
                    }
                };
                html.push_str(&format!(
                    "<{} id=\"{}\"{}>{}</{}>",
                    tag,
                    id,
                    data_line(block_depth, heading_src_line),
                    content,
                    tag
                ));
                heading_slug_buf.clear();
                current_heading = None;
            }

            Event::Start(Tag::Paragraph) => html.push_str(&format!(
                "<p{}>",
                data_line(block_depth, line_of(range.start))
            )),
            Event::End(TagEnd::Paragraph) => html.push_str("</p>\n"),

            Event::Start(Tag::BlockQuote(_)) => {
                html.push_str(&format!(
                    "<blockquote{}>",
                    data_line(block_depth, line_of(range.start))
                ));
                block_depth += 1;
            }
            Event::End(TagEnd::BlockQuote(_)) => {
                block_depth = block_depth.saturating_sub(1);
                html.push_str("</blockquote>\n");
            }

            Event::Start(Tag::CodeBlock(kind)) => {
                in_code_block = true;
                code_buf.clear();
                code_src_line = line_of(range.start);
                code_lang = match kind {
                    CodeBlockKind::Fenced(lang) => lang.to_string(),
                    CodeBlockKind::Indented => String::new(),
                };
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = false;
                if code_lang.trim().eq_ignore_ascii_case("math") {
                    let dl = data_line(block_depth, code_src_line);
                    html.push_str(&crate::math::render_display_block(&code_buf, &dl));
                    code_buf.clear();
                    code_lang.clear();
                    continue;
                }
                let highlighted = if code_lang.is_empty() {
                    html_escape(&code_buf)
                } else {
                    highlighter.highlight(&code_buf, &code_lang)
                };
                let lang_class = if code_lang.is_empty() {
                    String::new()
                } else {
                    format!(" class=\"language-{}\"", html_escape_attr(&code_lang))
                };
                let lang_label = if code_lang.is_empty() {
                    String::new()
                } else {
                    format!(
                        "<span class=\"codeblock-lang\">{}</span>",
                        html_escape(&code_lang)
                    )
                };
                // HTML5 attribute parsing collapses literal CR/LF to spaces.
                // Encode them as numeric entities so the JS-side copy
                // handler reads the original whitespace.
                let raw_attr = html_escape_attr(&code_buf)
                    .replace('\n', "&#10;")
                    .replace('\r', "&#13;");
                html.push_str(&format!(
                    "<div class=\"codeblock\" data-code=\"{}\"{}>{}<button type=\"button\" class=\"codeblock-copy\" aria-label=\"Copy code\" title=\"Copy code\"><svg viewBox=\"0 0 24 24\" fill=\"none\" stroke=\"currentColor\" stroke-width=\"2\" stroke-linecap=\"round\" stroke-linejoin=\"round\" aria-hidden=\"true\"><rect x=\"9\" y=\"9\" width=\"12\" height=\"12\" rx=\"2\"/><path d=\"M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1\"/></svg></button><pre><code{}>{}</code></pre></div>\n",
                    raw_attr, data_line(block_depth, code_src_line), lang_label, lang_class, highlighted
                ));
                code_buf.clear();
                code_lang.clear();
            }

            Event::Start(Tag::List(start)) => {
                let dl = data_line(block_depth, line_of(range.start));
                if let Some(n) = start {
                    html.push_str(&format!("<ol start=\"{}\"{}>", n, dl));
                } else {
                    html.push_str(&format!("<ul{}>", dl));
                }
            }
            Event::End(TagEnd::List(ordered)) => {
                if ordered {
                    html.push_str("</ol>\n");
                } else {
                    html.push_str("</ul>\n");
                }
            }
            // A list item holds blocks, so bump the depth while inside one so
            // its paragraphs aren't annotated as top-level.
            Event::Start(Tag::Item) => {
                html.push_str("<li>");
                block_depth += 1;
                item_depth += 1;
            }
            Event::End(TagEnd::Item) => {
                block_depth = block_depth.saturating_sub(1);
                item_depth = item_depth.saturating_sub(1);
                html.push_str("</li>\n");
            }

            Event::TaskListMarker(checked) => {
                html.push_str(&format!(
                    "<input type=\"checkbox\" class=\"task-list-checkbox\" disabled{}>",
                    if checked { " checked" } else { "" }
                ));
            }

            // ── Footnotes ────────────────────────────────────────────────────
            // The definition's inner content renders into `html` as usual;
            // we record where it starts so the matching End can `split_off`
            // the rendered body and divert it into the footnotes section.
            Event::Start(Tag::FootnoteDefinition(label)) => {
                // A second definition of the same label is recorded but its
                // body is dropped at End — see `footnote_def_seen`.
                footnote_def_duplicate = !footnote_def_seen.insert(label.to_string());
                let next = footnote_numbers.len() + 1;
                let num = *footnote_numbers.entry(label.to_string()).or_insert(next);
                footnote_def = Some((num, html.len()));
                // The definition body is split_off into the footnotes section;
                // bump depth so its paragraphs aren't annotated as top-level.
                block_depth += 1;
            }
            Event::End(TagEnd::FootnoteDefinition) => {
                if let Some((num, start)) = footnote_def.take() {
                    let body = html.split_off(start);
                    if !footnote_def_duplicate {
                        footnote_defs.push((num, body));
                    }
                }
                footnote_def_duplicate = false;
                block_depth = block_depth.saturating_sub(1);
            }
            Event::FootnoteReference(label) => {
                let next = footnote_numbers.len() + 1;
                let num = *footnote_numbers.entry(label.to_string()).or_insert(next);
                html.push_str(&format!(
                    "<sup class=\"footnote-ref\"><a id=\"fnref{}\" href=\"#fn{}\">{}</a></sup>",
                    num, num, num
                ));
            }

            // ── Tables ──────────────────────────────────────────────────────
            Event::Start(Tag::Table(alignments)) => {
                table_alignments = alignments;
                // The wrapper is the horizontal scroller. Auto table layout
                // squeezes columns to fit the reading width, which is what
                // broke short cells; `nowrap` below stops that, so a table
                // can now legitimately exceed its container. #content-scroll
                // is overflow-x:hidden, so without this the overflow would
                // be clipped rather than reachable.
                html.push_str(&format!(
                    "<div class=\"table-wrap\"><table{}>",
                    data_line(block_depth, line_of(range.start))
                ));
            }
            Event::End(TagEnd::Table) => {
                html.push_str("</table></div>\n");
                table_alignments.clear();
            }
            Event::Start(Tag::TableHead) => {
                in_table_head = true;
                col_index = 0;
                html.push_str("<thead><tr>");
            }
            Event::End(TagEnd::TableHead) => {
                in_table_head = false;
                html.push_str("</tr></thead><tbody>");
            }
            Event::Start(Tag::TableRow) => {
                col_index = 0;
                html.push_str("<tr>");
            }
            Event::End(TagEnd::TableRow) => html.push_str("</tr>"),
            Event::Start(Tag::TableCell) => {
                let align = table_alignments
                    .get(col_index)
                    .copied()
                    .unwrap_or(Alignment::None);
                cell_style = match align {
                    Alignment::Left => " style=\"text-align:left\"",
                    Alignment::Center => " style=\"text-align:center\"",
                    Alignment::Right => " style=\"text-align:right\"",
                    Alignment::None => "",
                };
                // Same split_off idiom as headings/footnotes: the open tag
                // can't be written yet because the `nowrap` class depends on
                // the cell's text, which only arrives as inner events.
                cell_start = html.len();
                cell_text_buf.clear();
                in_table_cell = true;
            }
            Event::End(TagEnd::TableCell) => {
                in_table_cell = false;
                let inner = html.split_off(cell_start);
                let tag = if in_table_head { "th" } else { "td" };
                html.push_str(&format!(
                    "<{tag}{}{}>{inner}</{tag}>",
                    cell_style,
                    if is_short_cell(&cell_text_buf) {
                        " class=\"nowrap\""
                    } else {
                        ""
                    },
                ));
                col_index += 1;
            }

            // ── Spans ────────────────────────────────────────────────────────
            // Alt text is plain text: span markup inside `![...]` must not
            // leak tags into the body.
            Event::Start(Tag::Emphasis | Tag::Strong | Tag::Strikethrough | Tag::Link { .. })
            | Event::End(
                TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough | TagEnd::Link,
            ) if in_image.is_some() => {}

            Event::Start(Tag::Emphasis) => html.push_str("<em>"),
            Event::End(TagEnd::Emphasis) => html.push_str("</em>"),

            Event::Start(Tag::Strong) => html.push_str("<strong>"),
            Event::End(TagEnd::Strong) => html.push_str("</strong>"),

            Event::Start(Tag::Strikethrough) => html.push_str("<del>"),
            Event::End(TagEnd::Strikethrough) => html.push_str("</del>"),

            Event::Start(Tag::Link { dest_url, .. }) => {
                if is_dangerous_link_scheme(&dest_url) {
                    // Render the link inert: keep its text, drop the scheme
                    // so it can never fire. Our in-app click handler already
                    // refuses to navigate these, but an exported standalone
                    // HTML file (`export_html`) carries the raw markup with
                    // no such interceptor — neutralizing here closes that gap
                    // and keeps links symmetric with the image gating.
                    html.push_str("<a class=\"md-link md-link-blocked\">");
                } else {
                    html.push_str(&format!(
                        "<a href=\"{}\" class=\"md-link\">",
                        html_escape_attr(&dest_url)
                    ));
                }
            }
            Event::End(TagEnd::Link) => html.push_str("</a>"),

            Event::Start(Tag::Image {
                dest_url, title, ..
            }) => {
                in_image = Some((dest_url.to_string(), title.to_string()));
                image_alt_buf.clear();
            }
            Event::End(TagEnd::Image) => {
                if let Some((src, title)) = in_image.take() {
                    html.push_str(&format!(
                        "<img{} alt=\"{}\" title=\"{}\" loading=\"lazy\">",
                        image_src_attrs(&src, base_dir),
                        html_escape(&image_alt_buf),
                        html_escape_attr(&title)
                    ));
                    if current_heading.is_some() {
                        heading_slug_buf.push_str(&image_alt_buf);
                    }
                    image_alt_buf.clear();
                }
            }

            // ── Leaf events ──────────────────────────────────────────────────
            Event::Text(text) => {
                if in_code_block {
                    code_buf.push_str(&text);
                } else if in_image.is_some() {
                    image_alt_buf.push_str(&text);
                } else if let Some(checked) = (item_depth > 0 || in_table_cell)
                    .then(|| inline_checkbox(source, &events[i..]))
                    .flatten()
                {
                    // `task-inline` tells it from an item's leading marker,
                    // which takes the bullet's place; this one sits in text.
                    html.push_str(&format!(
                        "<input type=\"checkbox\" class=\"task-list-checkbox task-inline\" disabled{}>",
                        if checked { " checked" } else { "" }
                    ));
                    skip = 2;
                } else {
                    html.push_str(&html_escape(&text));
                    if current_heading.is_some() {
                        heading_slug_buf.push_str(&text);
                    }
                    if in_table_cell {
                        cell_text_buf.push_str(&text);
                    }
                }
            }

            Event::Code(code) if in_image.is_some() => image_alt_buf.push_str(&code),
            Event::Code(code) => {
                html.push_str(&format!("<code>{}</code>", html_escape(&code)));
                if current_heading.is_some() {
                    heading_slug_buf.push_str(&code);
                }
                if in_table_cell {
                    cell_text_buf.push_str(&code);
                }
            }

            Event::InlineMath(tex) if in_image.is_some() => image_alt_buf.push_str(&tex),
            Event::InlineMath(tex) => {
                html.push_str(&crate::math::render_inline(&tex));
                if current_heading.is_some() {
                    heading_slug_buf.push_str(&tex);
                }
                if in_table_cell {
                    cell_text_buf.push_str(&tex);
                }
            }

            Event::DisplayMath(tex) if in_image.is_some() => image_alt_buf.push_str(&tex),
            Event::DisplayMath(tex) => {
                html.push_str(&crate::math::render_display_inline(&tex));
                if current_heading.is_some() {
                    heading_slug_buf.push_str(&tex);
                }
                if in_table_cell {
                    cell_text_buf.push_str(&tex);
                }
            }

            Event::SoftBreak => {
                if in_image.is_some() {
                    image_alt_buf.push(' ');
                } else {
                    // A single newline inside a paragraph. CommonMark
                    // renders it as a space; with "Preserve line breaks"
                    // on we emit a <br> so each source line stays on its
                    // own line. The slug always uses a space — a heading
                    // can't span a soft break, but keep IDs <br>-free.
                    if preserve_line_breaks {
                        html.push_str("<br>");
                    } else {
                        html.push(' ');
                    }
                    if current_heading.is_some() {
                        heading_slug_buf.push(' ');
                    }
                }
            }
            Event::HardBreak if in_image.is_some() => image_alt_buf.push(' '),
            Event::HardBreak => html.push_str("<br>"),

            Event::Rule => html.push_str(&format!(
                "<hr{}>\n",
                data_line(block_depth, line_of(range.start))
            )),

            // HTML in the source. Passed through unchanged it would be an
            // XSS vector (`<script>`, an `onerror=` handler), so it goes
            // through raw_html::filter: a fixed subset is rewritten, the
            // rest is shown as text. Covers block-level HTML and inline
            // spans (e.g. `<br>` within a paragraph). Inside a heading the
            // result is drained into the <hN> via `split_off`; raw HTML
            // deliberately does NOT contribute to the slug buffer, so IDs
            // stay clean.
            Event::Start(Tag::HtmlBlock) => html_block = Some(String::new()),
            Event::End(TagEnd::HtmlBlock) => {
                if let Some(block) = html_block.take() {
                    crate::raw_html::filter(&block, &mut open_html, &mut html, &image_attrs);
                }
                crate::raw_html::close_all(&mut open_html, &mut html);
            }
            Event::Html(raw) | Event::InlineHtml(raw) => {
                if in_image.is_some() {
                    image_alt_buf.push_str(&raw);
                } else if let Some(block) = html_block.as_mut() {
                    block.push_str(&raw);
                } else {
                    crate::raw_html::filter(&raw, &mut open_html, &mut html, &image_attrs);
                }
            }

            _ => {}
        }
    }

    // Flush the collected footnote definitions into a trailing section.
    // Definitions are ordered by their display number so the list reads
    // 1, 2, 3 regardless of the order they appeared in the source. Each
    // definition gets a back-reference arrow linking to its `[^label]`
    // call site; the body is rendered HTML, so the arrow is spliced just
    // before the closing `</p>` of the last paragraph when there is one,
    // otherwise simply appended.
    if !footnote_defs.is_empty() {
        footnote_defs.sort_by_key(|(num, _)| *num);
        html.push_str("<section class=\"footnotes\">\n<ol>\n");
        for (num, body) in &footnote_defs {
            let backref = format!(
                "<a href=\"#fnref{}\" class=\"footnote-backref\" aria-label=\"Back to reference {}\">\u{21a9}</a>",
                num, num
            );
            // Tuck the arrow inside the final paragraph — but only when a
            // paragraph really is the last block. `rfind` alone would also
            // match a `</p>` buried before a trailing list or code block and
            // splice the arrow mid-footnote; guard on nothing but whitespace
            // following the close so those cases fall through to an append.
            let body = match body.rfind("</p>\n") {
                Some(pos) if body[pos + "</p>\n".len()..].trim().is_empty() => {
                    format!("{}{}{}", &body[..pos], backref, &body[pos..])
                }
                _ => format!("{}{}", body, backref),
            };
            html.push_str(&format!("<li id=\"fn{}\">{}</li>\n", num, body));
        }
        html.push_str("</ol>\n</section>\n");
    }

    html
}

/// Resolve an image src into a local asset path, an inline passthrough, or
/// a gated remote URL — see [`ResolvedImage`].
///
/// `http(s)` and protocol-relative URLs are gated (no network on render);
/// `data:` URIs pass through inline. Local paths that resolve to an existing
/// file are canonicalized and stripped of the Windows `\\?\` verbatim prefix
/// so that `convertFileSrc` in the frontend produces a well-formed asset URL.
/// Missing files fall back to passthrough so the browser renders a
/// broken-image icon rather than a blank area.
fn resolve_image(src: &str, base_dir: Option<&Path>) -> ResolvedImage {
    // The gate is a security boundary, so it has to read the address the way
    // the webview will, not the way it is spelled:
    //  - schemes are case-insensitive (`HTTP://` loads like `http://`);
    //  - tabs and newlines are dropped from anywhere in an address, and
    //    spaces / control characters from its start (`ht\ttps://…`, which a
    //    Markdown destination can spell `ht&#9;tps://…`);
    //  - after `http:` or `https:` the slashes are optional and may be
    //    backslashes (`https:example.com`, `https:\\example.com`);
    //  - two leading slashes of either kind name a host (`/\example.com`),
    //    at least where the page itself is served over http (Windows).
    let probe: String = src
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let probe = probe.trim_start_matches(|c: char| c.is_ascii_whitespace() || c.is_control());
    let lower = probe.to_ascii_lowercase();
    if lower.starts_with("http:") || lower.starts_with("https:") || probe.starts_with("//") {
        return ResolvedImage::RemoteGated(src.to_string());
    }
    if lower.starts_with("data:") {
        return ResolvedImage::Passthrough(src.to_string());
    }
    // `\\server\share\a.png` is a real local path on Windows, so the
    // backslash forms are tried as files first; one that is no file is a
    // host name to the webview and must not come out as a live `src`.
    let names_a_host = probe
        .chars()
        .take(2)
        .filter(|c| matches!(c, '/' | '\\'))
        .count()
        == 2;
    let not_a_file = || {
        if names_a_host {
            ResolvedImage::RemoteGated(src.to_string())
        } else {
            ResolvedImage::Passthrough(src.to_string())
        }
    };

    let base = match base_dir {
        Some(d) => d,
        None => return not_a_file(),
    };

    let resolve = |s: &str| {
        if Path::new(s).is_absolute() {
            std::path::PathBuf::from(s)
        } else {
            base.join(s)
        }
    };
    let mut path = resolve(src);
    if !path.is_file() {
        // A destination is a URL, so `with%20space.png` names `with space.png`
        // (links decode the same way). Raw first: a file may really have `%` in its name.
        path = resolve(&crate::commands::percent_decode(src));
        if !path.is_file() {
            return not_a_file();
        }
    }

    let canonical = std::fs::canonicalize(&path).unwrap_or(path);
    let stripped = crate::commands::strip_windows_verbatim(canonical);
    ResolvedImage::AssetPath(stripped.to_string_lossy().into_owned())
}

/// A checkbox written in running text: `[ ]`, `[x]` or `[X]` standing alone
/// (whitespace, a table's `|`, or the edge of the text on both sides). Only
/// asked about inside a list item or a table cell; standard Markdown has a
/// checkbox only at the start of a list item, so this is OxideMD's own
/// extension and other programs show the brackets.
///
/// `at` starts at the candidate `[`. The parser reports an unescaped bracket
/// as a text event of its own, so the three events are checked as written;
/// `\[x]` arrives as `[x` and never matches, and code is not text at all.
fn inline_checkbox(source: &str, at: &[(Event, Range<usize>)]) -> Option<bool> {
    let [
        (Event::Text(open), a),
        (Event::Text(mark), b),
        (Event::Text(close), c),
        ..,
    ] = at
    else {
        return None;
    };
    if &**open != "[" || &**close != "]" || a.len() != 1 || a.end != b.start || b.end != c.start {
        return None;
    }
    let checked = match &**mark {
        " " => false,
        "x" | "X" => true,
        _ => return None,
    };
    let bytes = source.as_bytes();
    let edge = |b: Option<&u8>| b.is_none_or(|b| b.is_ascii_whitespace() || *b == b'|');
    let before = a.start.checked_sub(1).and_then(|p| bytes.get(p));
    (a.start == 0 || edge(before))
        .then_some(checked)
        .filter(|_| edge(bytes.get(c.end)))
}

/// The attributes that carry an image's address, with a leading space.
/// Shared by Markdown images and `<img>` in the document's own HTML, so
/// neither can produce a remote image with a live `src`.
///
/// Remote images get a neutral `data-oxide-remote-src` (never a live `src`)
/// plus a class the frontend and CSS key off, so an untrusted doc can't
/// phone home on render; the frontend promotes them to `src` only when the
/// user has opted into remote images. Local images also carry their mtime:
/// the frontend appends it to the asset URL so a reload after the file
/// changed on disk gets past the webview's image cache, while an untouched
/// file keeps the same URL (the edit preview relies on that to leave its
/// <img> in place).
fn image_src_attrs(src: &str, base_dir: Option<&Path>) -> String {
    let (attr, value, class, version) = match resolve_image(src, base_dir) {
        ResolvedImage::AssetPath(p) => {
            let v = image_version(&p);
            ("data-oxide-src", p, "", v)
        }
        ResolvedImage::Passthrough(u) => ("src", u, "", String::new()),
        ResolvedImage::RemoteGated(u) => (
            "data-oxide-remote-src",
            u,
            " class=\"md-remote-image\"",
            String::new(),
        ),
    };
    format!("{class} {attr}=\"{}\"{version}", html_escape_attr(&value))
}

/// ` data-oxide-v="<mtime ms>"` for a resolved local image, or empty when
/// the mtime can't be read (the URL then just never changes, as before).
fn image_version(path: &str) -> String {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!(" data-oxide-v=\"{}\"", d.as_millis()))
        .unwrap_or_default()
}

/// True when a link `href` uses a scheme that can execute script or
/// smuggle active content if the anchor is ever followed outside our
/// click interceptor (notably the standalone file `export_html` writes).
/// Such links are rendered without an `href` so the document text stays
/// but the scheme can't fire. Mirrors the case/whitespace care in
/// `resolve_image`: URL schemes are case-insensitive and the webview
/// ignores leading whitespace/control chars before the scheme, so the
/// gate matches on a trimmed, lowercased probe rather than naively.
fn is_dangerous_link_scheme(href: &str) -> bool {
    // Browsers strip tab/newline/CR from anywhere in a URL before parsing
    // the scheme, and pulldown-cmark decodes HTML entities in link
    // destinations — so `java&#9;script:` arrives here as a literal
    // `java<TAB>script:`. Strip those characters first (the same filter
    // raw_html.rs's safe_url applies) so the gate sees what a browser
    // would actually navigate to.
    let cleaned: String = href
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let probe = cleaned.trim_start_matches(|c: char| c.is_ascii_whitespace() || c.is_control());
    let lower = probe.to_ascii_lowercase();
    lower.starts_with("javascript:") || lower.starts_with("vbscript:") || lower.starts_with("data:")
}

fn slugify(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugify_basic() {
        assert_eq!(slugify("Hello World"), "hello-world");
    }

    #[test]
    fn slugify_collapses_runs_of_punctuation() {
        assert_eq!(slugify("Hello --- World!!!"), "hello-world");
    }

    #[test]
    fn slugify_trims_edges() {
        assert_eq!(slugify("  spaced  "), "spaced");
    }

    #[test]
    fn slugify_empty() {
        assert_eq!(slugify(""), "");
        assert_eq!(slugify("!!!"), "");
    }

    #[test]
    fn slugify_keeps_unicode_letters() {
        // is_alphanumeric() in Rust accepts unicode letters.
        assert_eq!(slugify("Café au lait"), "café-au-lait");
    }

    #[test]
    fn render_plain_paragraph() {
        let out = render("hello world", None);
        assert_eq!(out, "<p data-source-line=\"1\">hello world</p>\n");
    }

    #[test]
    fn render_escapes_text_content() {
        let out = render("a < b & c", None);
        assert!(out.contains("&lt;"));
        assert!(out.contains("&amp;"));
        assert!(!out.contains("<b "));
    }

    #[test]
    fn render_inline_html_keeps_the_tag_and_drops_the_handler() {
        let out = render("<u onclick=\"x\">b</u> <b>c</b>", None);
        assert!(out.contains("<u>b</u> <b>c</b>"), "got: {out}");
        assert!(!out.contains("onclick"), "got: {out}");
    }

    #[test]
    fn render_unordered_list() {
        let out = render("- one\n- two\n", None);
        assert!(out.contains("<ul data-source-line=\"1\">"));
        assert!(out.contains("<li>one</li>"));
        assert!(out.contains("<li>two</li>"));
    }

    #[test]
    fn render_ordered_list_with_start() {
        let out = render("3. a\n4. b\n", None);
        assert!(out.contains("<ol start=\"3\""));
    }

    #[test]
    fn render_code_block_unlabeled_escapes() {
        let out = render("```\n<html>\n```\n", None);
        assert!(out.contains("<pre><code>"));
        assert!(out.contains("&lt;html&gt;"));
    }

    #[test]
    fn render_code_block_labeled_sets_class() {
        let out = render("```rust\nfn main() {}\n```\n", None);
        assert!(out.contains("class=\"language-rust\""));
    }

    #[test]
    fn render_inline_code_escapes() {
        let out = render("use `<tag>` here", None);
        assert!(out.contains("<code>&lt;tag&gt;</code>"));
    }

    #[test]
    fn render_link_escapes_href() {
        let out = render("[x](https://example.com/?a=1&b=2)", None);
        assert!(out.contains("href=\"https://example.com/?a=1&amp;b=2\""));
        assert!(out.contains("class=\"md-link\""));
    }

    #[test]
    fn render_link_javascript_scheme_is_neutralized() {
        // A `javascript:` href must never reach the rendered markup — it
        // would execute if the anchor were followed outside our click
        // interceptor (e.g. an exported standalone HTML file).
        let out = render("[click](javascript:alert(1))", None);
        assert!(
            !out.contains("href=\"javascript"),
            "javascript: href leaked: {out}"
        );
        assert!(
            out.contains("class=\"md-link md-link-blocked\""),
            "not marked blocked: {out}"
        );
        // The link text is preserved.
        assert!(out.contains(">click</a>"), "link text lost: {out}");
    }

    #[test]
    fn render_link_neutralizes_scheme_case_and_whitespace_variants() {
        // The gate is a security control: a case-variant scheme or
        // webview-ignored leading whitespace must not slip a live href
        // through.
        for href in [
            "JavaScript:alert(1)",
            "  javascript:alert(1)",
            "\tvbscript:msgbox(1)",
            "data:text/html,<script>alert(1)</script>",
            "VBScript:msgbox(1)",
        ] {
            let md = format!("[x]({href})");
            let out = render(&md, None);
            assert!(
                out.contains("md-link-blocked") && !out.contains(" href="),
                "scheme variant not neutralized: {href:?} -> {out}"
            );
        }
    }

    #[test]
    fn render_link_neutralizes_scheme_smuggled_with_control_chars() {
        // Browsers strip tab/newline/CR from anywhere in a URL, and
        // pulldown-cmark decodes HTML entities in destinations — so
        // `java&#9;script:` arrives as a literal control char inside the
        // scheme. The gate must see what the browser would navigate to.
        for href in [
            "java&#9;script:alert(1)",
            "java&#10;script:alert(1)",
            "java&#13;script:alert(1)",
            "jav&#9;a&#10;script:alert(1)",
        ] {
            let md = format!("[x]({href})");
            let out = render(&md, None);
            assert!(
                out.contains("md-link-blocked") && !out.contains(" href="),
                "control-char scheme not neutralized: {href:?} -> {out}"
            );
        }
    }

    #[test]
    fn render_link_safe_schemes_keep_href() {
        // Regression: ordinary links (http/https/mailto/relative) must
        // still get a live href.
        assert!(render("[a](https://example.com)", None).contains("href=\"https://example.com\""));
        assert!(render("[a](mailto:x@y.z)", None).contains("href=\"mailto:x@y.z\""));
        assert!(render("[a](./other.md)", None).contains("href=\"./other.md\""));
    }

    #[test]
    fn render_table_with_alignment() {
        let md = "| a | b |\n|:--|--:|\n| 1 | 2 |\n";
        let out = render(md, None);
        assert!(out.contains("<table data-source-line=\"1\">"));
        assert!(out.contains("<thead>"));
        assert!(out.contains("style=\"text-align:left\""));
        assert!(out.contains("style=\"text-align:right\""));
        // The wrapper is what scrolls when a table outgrows the reading width.
        assert!(out.contains("<div class=\"table-wrap\"><table"));
        assert!(out.contains("</table></div>"));
    }

    #[test]
    fn render_table_marks_short_cells_nowrap() {
        let md = "| Status | Notes |\n| --- | --- |\n\
                  | Pass ✅️ | A comment long enough to be worth wrapping |\n";
        let out = render(md, None);
        // The short status cell keeps its content on one line…
        assert!(out.contains(">Pass ✅️</td>"));
        assert!(out.contains("<td class=\"nowrap\">Pass ✅️</td>"));
        // …while the long prose cell is left free to wrap.
        assert!(out.contains("<td>A comment long enough to be worth wrapping</td>"));
        // Inline code counts toward the cell's text, not its markup length:
        // `<code>` tags alone would push this past the threshold.
        let coded = render("| a |\n| --- |\n| `{{l.insamount}}` |\n", None);
        assert!(coded.contains("<td class=\"nowrap\"><code>{{l.insamount}}</code></td>"));
    }

    #[test]
    fn render_heading_assigns_id() {
        let out = render("# Hello World\n", None);
        assert!(out.contains("<h1 id=\"hello-world\""));
        assert!(out.contains("Hello World"));
        assert!(out.contains("</h1>"));
    }

    #[test]
    fn render_heading_duplicate_ids_disambiguated() {
        let out = render("# Intro\n\n# Intro\n", None);
        assert!(out.contains("<h1 id=\"intro\""));
        assert!(out.contains("<h1 id=\"intro-1\""));
    }

    #[test]
    fn render_heading_slug_collides_with_disambiguation_suffix() {
        // "Step 1" slugs to "step-1"; the 2nd "Step" would naively also
        // become "step-1". Each heading must still get a unique id.
        let out = render("# Step 1\n\n# Step\n\n# Step\n", None);
        assert!(out.contains("<h1 id=\"step-1\""));
        assert!(out.contains("<h1 id=\"step\""));
        assert!(
            out.contains("<h1 id=\"step-2\""),
            "collision not resolved: {out}"
        );
        // The first "step-1" (from "Step 1") must not be reused by a later heading.
        assert_eq!(
            out.matches("id=\"step-1\"").count(),
            1,
            "duplicate id: {out}"
        );
    }

    #[test]
    fn render_heading_with_bold_preserves_inline_tag_inside_hn() {
        let out = render("## **bold** x\n", None);
        // The <strong> must be INSIDE <h2>, not orphaned before it.
        assert!(
            out.contains("<h2 id=\"bold-x\" data-source-line=\"1\"><strong>bold</strong> x</h2>"),
            "unexpected output: {out}"
        );
    }

    #[test]
    fn render_heading_with_ampersand_has_clean_slug() {
        // Regression: the old code built the slug from HTML-escaped text,
        // so "Hello & World" became "hello-amp-world" via "&amp;". The
        // slug must come from the raw plain text.
        let out = render("## Hello & World\n", None);
        assert!(out.contains("id=\"hello-world\""));
        assert!(!out.contains("hello-amp-world"));
        // And the display text must still be properly entity-escaped.
        assert!(out.contains("Hello &amp; World"));
    }

    #[test]
    fn render_heading_with_inline_code_preserves_code_inside_hn() {
        let out = render("## `code` x\n", None);
        assert!(
            out.contains("<h2 id=\"code-x\" data-source-line=\"1\"><code>code</code> x</h2>"),
            "unexpected output: {out}"
        );
    }

    #[test]
    fn render_heading_with_image_uses_alt_in_slug() {
        let out = render("## ![alt](img.png) x\n", None);
        // Alt contributes to the slug; the <img> tag stays inside <h2>.
        assert!(out.contains("id=\"alt-x\""), "unexpected output: {out}");
        assert!(out.contains("<h2 id=\"alt-x\" data-source-line=\"1\"><img src="));
        assert!(out.contains("</h2>"));
    }

    #[test]
    fn render_heading_with_link_preserves_anchor_inside_hn() {
        let out = render("## [see](./x.md) this\n", None);
        assert!(out.contains("<h2 id=\"see-this\""));
        assert!(out.contains("<a href=\"./x.md\""));
        assert!(out.contains("see</a>"));
        assert!(out.contains("</h2>"));
    }

    #[test]
    fn render_heading_with_emphasis_preserves_em_inside_hn() {
        let out = render("### *emph* rest\n", None);
        assert!(
            out.contains("<h3 id=\"emph-rest\" data-source-line=\"1\"><em>emph</em> rest</h3>")
        );
    }

    #[test]
    fn render_hr() {
        let out = render("---\n", None);
        assert!(out.contains("<hr"));
    }

    #[test]
    fn render_blockquote() {
        let out = render("> quoted\n", None);
        assert!(out.contains("<blockquote data-source-line=\"1\">"));
        assert!(out.contains("quoted"));
        assert!(out.contains("</blockquote>"));
    }

    #[test]
    fn render_strikethrough() {
        let out = render("~~gone~~", None);
        assert!(out.contains("<del>gone</del>"));
    }

    #[test]
    fn render_soft_break_is_space_by_default() {
        // A single newline inside a paragraph is CommonMark "soft break"
        // territory: rendered as a space, so the two lines join.
        let out = render_with("line one\nline two", None, false);
        assert!(out.contains("line one line two"));
        assert!(!out.contains("<br>"));
    }

    #[test]
    fn render_soft_break_is_br_when_preserve_line_breaks() {
        let out = render_with("line one\nline two", None, true);
        assert!(out.contains("line one<br>line two"));
    }

    #[test]
    fn render_hard_break_is_br_regardless_of_setting() {
        // Two trailing spaces force a hard break — always a <br>, whether
        // or not soft breaks are being preserved.
        assert!(render_with("a  \nb", None, false).contains("a<br>b"));
        assert!(render_with("a  \nb", None, true).contains("a<br>b"));
    }

    #[test]
    fn render_task_list_unchecked_emits_disabled_checkbox() {
        let out = render("- [ ] todo\n", None);
        assert!(
            out.contains("task-list-checkbox") && out.contains("disabled"),
            "task list missing checkbox markup: {out}"
        );
        assert!(
            !out.contains("checked"),
            "unchecked task should not have `checked`: {out}"
        );
    }

    #[test]
    fn render_task_list_checked_emits_checked_checkbox() {
        let out = render("- [x] done\n", None);
        assert!(out.contains("task-list-checkbox"));
        assert!(out.contains("checked"));
    }

    #[test]
    fn render_code_block_wraps_with_codeblock_div_and_data_code() {
        let out = render("```\nhello\nworld\n```\n", None);
        assert!(
            out.contains("class=\"codeblock\""),
            "missing wrapper: {out}"
        );
        assert!(out.contains("data-code=\""), "missing data-code: {out}");
        // Newlines get encoded as numeric entities so HTML5 attribute
        // parsing doesn't normalize them to spaces.
        assert!(
            out.contains("hello&#10;world&#10;"),
            "newlines not encoded: {out}"
        );
        // And the original <pre><code> structure is still there.
        assert!(out.contains("<pre><code>"), "lost pre/code: {out}");
    }

    #[test]
    fn render_code_block_with_language_emits_lang_label() {
        let out = render("```rust\nfn x() {}\n```\n", None);
        assert!(
            out.contains("codeblock-lang"),
            "missing lang label span: {out}"
        );
        assert!(out.contains(">rust</span>"), "lang text wrong: {out}");
    }

    #[test]
    fn resolve_image_remote_is_gated() {
        // http(s) and protocol-relative URLs are gated — they must not
        // become a live `src` that fires a request on render.
        assert_eq!(
            resolve_image("https://example.com/a.png", None),
            ResolvedImage::RemoteGated("https://example.com/a.png".into())
        );
        assert_eq!(
            resolve_image("http://example.com/a.png", None),
            ResolvedImage::RemoteGated("http://example.com/a.png".into())
        );
        assert_eq!(
            resolve_image("//cdn.example.com/a.png", None),
            ResolvedImage::RemoteGated("//cdn.example.com/a.png".into())
        );
    }

    #[test]
    fn resolve_image_gates_case_and_whitespace_variants() {
        // The gate is a security control, so it must not be defeated by a
        // case-variant scheme or webview-ignored leading whitespace — those
        // would otherwise fall through to a live-passthrough `src` and leak
        // the reader's IP on render even with remote images disabled.
        for variant in [
            "HTTP://example.com/a.png",
            "HTTPS://example.com/a.png",
            "HttpS://example.com/a.png",
            "  http://example.com/a.png",
            "\thttps://example.com/a.png",
        ] {
            assert_eq!(
                resolve_image(variant, None),
                ResolvedImage::RemoteGated(variant.into()),
                "scheme variant not gated: {variant:?}"
            );
        }
    }

    #[test]
    fn resolve_image_data_uri_passes_through() {
        // data: URIs are self-contained — no network, so they stay inline.
        assert_eq!(
            resolve_image("data:image/png;base64,AAAA", None),
            ResolvedImage::Passthrough("data:image/png;base64,AAAA".into())
        );
    }

    #[test]
    fn resolve_image_no_base_dir_passthrough() {
        assert_eq!(
            resolve_image("./a.png", None),
            ResolvedImage::Passthrough("./a.png".into())
        );
    }

    #[test]
    fn resolve_image_missing_file_passthrough() {
        let base = std::path::Path::new("/definitely/does/not/exist");
        assert_eq!(
            resolve_image("nope.png", Some(base)),
            ResolvedImage::Passthrough("nope.png".into())
        );
    }

    #[test]
    fn resolve_image_local_file_returns_asset_path() {
        // Write a real file under a temp dir, pass its parent as base_dir,
        // and check we get back an AssetPath with the canonical absolute
        // path — free of the Windows `\\?\` verbatim prefix.
        let dir = std::env::temp_dir().join(format!(
            "oxidemd-img-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("pic.png");
        std::fs::write(&img, b"not-real-png-bytes").unwrap();

        let resolved = resolve_image("pic.png", Some(&dir));
        match resolved {
            ResolvedImage::AssetPath(p) => {
                assert!(!p.starts_with(r"\\?\"), "verbatim prefix leaked: {p}");
                assert!(p.ends_with("pic.png"), "path missing filename: {p}");
            }
            other => panic!("expected AssetPath, got {other:?}"),
        }

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resolve_image_percent_encoded_path_finds_the_file() {
        let dir = std::env::temp_dir().join(format!("oxidemd-pct-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("with space.png"), b"x").unwrap();
        std::fs::write(dir.join("lit%20eral.png"), b"x").unwrap();

        for src in ["with%20space.png", "with space.png", "lit%20eral.png"] {
            match resolve_image(src, Some(&dir)) {
                ResolvedImage::AssetPath(p) => {
                    let name = std::path::Path::new(&p)
                        .file_name()
                        .unwrap()
                        .to_string_lossy()
                        .into_owned();
                    let want = if src.starts_with("lit") {
                        "lit%20eral.png"
                    } else {
                        "with space.png"
                    };
                    assert_eq!(name, want, "{src}");
                }
                other => panic!("{src}: expected AssetPath, got {other:?}"),
            }
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_image_alt_keeps_inline_code_and_emits_no_body_markup() {
        let out = render("![alt with `code` and *em* inside](x.png)", None);
        assert!(out.contains("alt=\"alt with code and em inside\""), "{out}");
        assert!(!out.contains("<code>"), "{out}");
        assert!(!out.contains("<em>"), "{out}");
    }

    #[test]
    fn render_local_image_emits_data_oxide_src() {
        // A real local file must go into data-oxide-src (not src) so the
        // frontend can route it through the asset protocol.
        let dir = std::env::temp_dir().join(format!(
            "oxidemd-render-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("pic.png");
        std::fs::write(&img, b"bytes").unwrap();

        let out = render("![alt](pic.png)", Some(&dir));
        assert!(
            out.contains("data-oxide-src=\""),
            "local image didn't route through data-oxide-src: {out}"
        );
        assert!(!out.contains("src=\"pic.png\""));
        assert!(out.contains("alt=\"alt\""));

        // The version attribute is the file's mtime, so a rewritten image
        // yields a different value (the frontend uses it to bust the
        // webview's cache on reload) while an untouched one stays stable.
        let version = |html: &str| {
            let i = html.find("data-oxide-v=\"").expect("data-oxide-v missing") + 14;
            html[i..html[i..].find('"').unwrap() + i].to_string()
        };
        let v1 = version(&out);
        assert_eq!(v1, version(&render("![alt](pic.png)", Some(&dir))));
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&img)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert_ne!(v1, version(&render("![alt](pic.png)", Some(&dir))));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn render_remote_image_is_gated_not_live() {
        let out = render("![a](https://example.com/a.png)", None);
        // Gated: a neutral data attribute plus the marker class, never a
        // live `src` that would fire a request on render.
        assert!(
            out.contains("data-oxide-remote-src=\"https://example.com/a.png\""),
            "remote url not gated: {out}"
        );
        assert!(
            out.contains("class=\"md-remote-image\""),
            "missing marker class: {out}"
        );
        assert!(!out.contains("data-oxide-src"));
        // A leading space distinguishes a real `src=` attribute from the
        // `…-src=` tail of `data-oxide-remote-src`.
        assert!(
            !out.contains(" src=\"https"),
            "remote url leaked into live src: {out}"
        );
    }

    #[test]
    fn raw_block_html_script_is_escaped_not_executed() {
        let out = render("<script>alert(1)</script>\n", None);
        assert!(!out.contains("<script>"));
        assert!(!out.contains("</script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    #[test]
    fn raw_block_html_img_loses_its_handler() {
        let out = render("<img src=x onerror=\"alert(1)\">\n", None);
        assert!(out.contains("<img"), "the image itself renders: {out}");
        assert!(!out.contains("onerror"), "its handler does not: {out}");
    }

    #[test]
    fn raw_inline_html_renders() {
        // A `<b>` inside a paragraph is emitted as Event::InlineHtml by
        // pulldown-cmark, one event per tag, with the text between as Text.
        let out = render("paragraph with <b>bold</b> html\n", None);
        assert!(out.contains("paragraph with <b>bold</b> html"), "{out}");
    }

    #[test]
    fn raw_html_block_wraps_markdown() {
        // The README pattern: an HTML container, a blank line, Markdown.
        let out = render(
            "<div align=\"center\">\n\n# Title\n\n</div>\n\n<details>\n<summary>More</summary>\n\n- item\n\n</details>\n",
            None,
        );
        let div = out.find("<div align=\"center\">").expect("div opens");
        let h1 = out.find("<h1 id=\"title\"").expect("heading renders");
        let close = out.find("</div>").expect("div closes");
        assert!(
            div < h1 && h1 < close,
            "the heading sits inside the div: {out}"
        );
        assert!(
            out.contains("<details>") && out.contains("<summary>More</summary>"),
            "{out}"
        );
        assert!(out.contains("<li>item</li>"), "{out}");
    }

    #[test]
    fn raw_html_tag_spanning_lines_is_one_tag() {
        let out = render(
            "<p align=\"center\">\n<img\n  src=\"https://example.com/a.png\"\n  width=\"120\">\n</p>\n",
            None,
        );
        assert!(out.contains("width=\"120\""), "{out}");
        assert!(!out.contains("&lt;img"), "{out}");
    }

    #[test]
    fn raw_html_remote_image_is_gated_like_a_markdown_one() {
        let out = render("<img src=\"https://example.com/a.png\">\n", None);
        assert!(
            out.contains("data-oxide-remote-src=\"https://example.com/a.png\""),
            "{out}"
        );
        assert!(!out.contains(" src=\""), "no live src: {out}");
        // The document cannot write the renderer's own image attributes.
        let forged = render(
            "<img data-oxide-src=\"/etc/passwd\" data-oxide-remote-src=\"https://x.y\">\n",
            None,
        );
        assert!(!forged.contains("data-oxide"), "{forged}");
    }

    #[test]
    fn raw_html_unclosed_link_ends_with_its_paragraph() {
        let out = render("one <a href=\"https://example.com\">link\n\ntwo\n", None);
        let close = out.find("</a>").expect("the link is closed");
        assert!(
            close < out.find("two").unwrap(),
            "before the next paragraph: {out}"
        );
    }

    #[test]
    fn raw_html_hostile_document_end_to_end() {
        // What `open_file`, the preview and `export_html` all receive. The
        // exported file has no CSP and no click handler, so this output is
        // its only defence.
        let out = render(
            "# T <img src=x onerror=alert(1)>\n\n<script>alert(1)</script>\n\n<div onclick=\"alert(1)\" style=\"position:fixed\" id=\"content\">\n\ntext <a href=\"&#106;avascript&#58;alert(1)\">x</a> <iframe src=\"https://evil.example\"></iframe>\n\n</div>\n\n| a |\n| - |\n| <svg onload=alert(1)> |\n",
            None,
        );
        let lower = out.to_ascii_lowercase();
        for bad in [
            "<script",
            "<iframe",
            "<svg",
            "onerror=",
            "onclick=",
            "style=\"position",
            "id=\"content\"",
            "javascript:",
            "href=\"&#",
        ] {
            assert!(!lower.contains(bad), "{bad} survived: {out}");
        }
        // A tag that is not allowed is still there, as text the reader sees.
        assert!(out.contains("&lt;svg onload=alert(1)&gt;"), "{out}");
        assert!(out.contains("<div>"), "the container itself renders: {out}");
    }

    #[test]
    fn remote_image_is_gated_however_its_address_is_spelled() {
        // Every one of these loads from example.com in a webview.
        for src in [
            "https:example.com/a.png",
            "https:/example.com/a.png",
            "HTTPS:\\\\example.com\\a.png",
            "http:example.com/a.png",
            "ht\ttps://example.com/a.png",
            "//example.com/a.png",
            "/\\example.com/a.png",
            "\\/example.com/a.png",
            "\\\\example.com\\a.png",
        ] {
            assert!(
                matches!(resolve_image(src, None), ResolvedImage::RemoteGated(_)),
                "{src:?} is not gated"
            );
            let html = render(&format!("<img src=\"{src}\">\n"), None);
            assert!(!html.contains(" src=\""), "{src:?} as html: {html}");
        }
        // The same through Markdown, where a reference can spell the tab.
        for md in [
            "![](https:example.com/a.png)",
            "![](<https:\\\\example.com\\a.png>)",
            "![](ht&#9;tps://example.com/a.png)",
            "![](</\\example.com/a.png>)",
        ] {
            let html = render(md, None);
            assert!(!html.contains(" src=\""), "{md:?}: {html}");
        }
    }

    #[test]
    fn inline_checkboxes_in_list_items_and_table_cells() {
        let boxes = |md: &str| {
            let out = render(md, None);
            (
                out.matches("task-inline\" disabled>").count(),
                out.matches("task-inline\" disabled checked>").count(),
                out,
            )
        };
        // In a bullet's text: the bullet stays, the boxes sit in the text.
        let (open, done, out) = boxes("- milk [x] and eggs [ ] and\n");
        assert_eq!((open, done), (1, 1), "{out}");
        assert!(out.contains("<li>milk <input"), "{out}");
        // A leading marker is still the standard task item, not an inline box.
        let (open, done, out) = boxes("- [ ] lead [X] later\n");
        assert_eq!((open, done), (0, 1), "{out}");
        assert_eq!(
            out.matches("class=\"task-list-checkbox\" disabled>")
                .count(),
            1,
            "{out}"
        );
        // In table cells, with or without spaces around, in head and body.
        let (open, done, out) = boxes("| a [x] | [ ] |\n| - | - |\n|[X]| it's \"q\" [ ] |\n");
        assert_eq!((open, done), (2, 2), "{out}");
        // Not a checkbox: escaped, code, a link, glued to a word, other marks.
        for md in [
            "- a \\[x] b\n",
            "- `[x]` and `[ ]`\n",
            "- [x](https://example.com) link\n",
            "- a[x] b [x]c [y] [xx] []\n",
            "| `[ ]` | \\[ ] |\n| - | - |\n",
        ] {
            let (open, done, out) = boxes(md);
            assert_eq!((open, done), (0, 0), "{md:?}: {out}");
        }
        // And nowhere outside a list item or a table cell.
        let (open, done, out) = boxes("para [x] and [ ]\n\n# head [x]\n\n> quote [ ]\n");
        assert_eq!((open, done), (0, 0), "{out}");
        assert!(out.contains("para [x] and [ ]"), "{out}");
    }

    #[test]
    fn raw_html_heading_gets_no_id() {
        // The outline counts headings by their id; a raw one must not shift it.
        let out = render("<h1 align=\"center\" id=\"x\">Raw</h1>\n\n# Real\n", None);
        assert!(out.contains("<h1 align=\"center\">Raw</h1>"), "{out}");
        assert_eq!(out.matches(" id=\"").count(), 1, "{out}");
    }

    #[test]
    fn raw_inline_script_in_paragraph_is_escaped() {
        let out = render("before <script>alert(1)</script> after\n", None);
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    #[test]
    fn raw_html_inside_heading_is_escaped() {
        let out = render("# Hello <script>alert(1)</script>\n", None);
        assert!(!out.contains("<script>"));
        assert!(out.contains("&lt;script&gt;"));
    }

    #[test]
    fn render_footnote_links_reference_and_definition() {
        let out = render("Text[^1].\n\n[^1]: The note.\n", None);
        // Reference site: a superscript anchor pointing at the definition.
        assert!(
            out.contains("<sup class=\"footnote-ref\"><a id=\"fnref1\" href=\"#fn1\">1</a></sup>"),
            "missing footnote reference markup: {out}"
        );
        // Definitions flush into a trailing <section class="footnotes">.
        assert!(
            out.contains("<section class=\"footnotes\">"),
            "missing footnotes section: {out}"
        );
        assert!(
            out.contains("<li id=\"fn1\">"),
            "missing footnote definition item: {out}"
        );
        assert!(out.contains("The note."), "footnote body lost: {out}");
        // And a back-reference arrow links the definition to its call site.
        assert!(
            out.contains("href=\"#fnref1\" class=\"footnote-backref\""),
            "missing footnote back-reference: {out}"
        );
    }

    #[test]
    fn render_duplicate_footnote_definition_renders_once() {
        // Two definitions of the same label would otherwise emit two
        // elements with id="fn1" — invalid HTML, and the second definition
        // silently unreachable. The first definition wins; the duplicate is
        // dropped entirely.
        let out = render("Text[^a].\n\n[^a]: First.\n\n[^a]: Second.\n", None);
        assert_eq!(
            out.matches("id=\"fn1\"").count(),
            1,
            "duplicate fn id: {out}"
        );
        assert!(out.contains("First."), "first definition lost: {out}");
        assert!(
            !out.contains("Second."),
            "duplicate definition leaked: {out}"
        );
        // A reference after the duplicate still resolves to the one number.
        let out = render("[^a] and [^a] again.\n\n[^a]: Only.\n", None);
        assert_eq!(
            out.matches("id=\"fn1\"").count(),
            1,
            "duplicate fn id: {out}"
        );
        assert!(out.contains("Only."), "definition lost: {out}");
    }

    #[test]
    fn render_heading_explicit_id_overrides_slug() {
        let out = render("# Hello World {#custom}\n", None);
        // The explicit `{#id}` wins over the auto-generated slug.
        assert!(
            out.contains("<h1 id=\"custom\""),
            "explicit id not used: {out}"
        );
        assert!(
            !out.contains("id=\"hello-world\""),
            "auto slug leaked: {out}"
        );
        assert!(out.contains("Hello World"));
    }

    #[test]
    fn render_heading_explicit_id_still_disambiguates() {
        // An explicit `{#custom}` still flows through `heading_counts`, so a
        // later auto-slug that collides with it gets a `-1` suffix.
        let out = render("# A {#custom}\n\n# Custom\n", None);
        assert!(
            out.contains("<h1 id=\"custom\""),
            "explicit id not used: {out}"
        );
        assert!(
            out.contains("<h1 id=\"custom-1\""),
            "collision not disambiguated: {out}"
        );
    }

    #[test]
    fn render_heading_explicit_id_cannot_break_out_of_the_attribute() {
        // pulldown-cmark's `{#id}` accepts `"` and other attribute-breaking
        // characters. Interpolated raw they would inject a live attribute
        // (full script execution in the webview / exported file). Only
        // [A-Za-z0-9_-] may survive; everything else is filtered out, and a
        // wholly-invalid id falls back to the auto slug.
        let out = render("# Hi {#a\"onmouseover=\"alert(1)}\n", None);
        // No attribute breakout: the quotes/equals that would open a second
        // attribute are gone, so nothing lands outside the id value.
        assert!(
            !out.contains("onmouseover=\""),
            "attribute breakout leaked: {out}"
        );
        assert!(!out.contains("alert(1)"), "injected payload leaked: {out}");
        assert!(
            out.contains("<h1 id=\"aonmouseoveralert1\""),
            "filtered id: {out}"
        );

        // Unquoted-attribute variant, and a quote-only id falling back to slug.
        let out = render("# Hi {#a\"onclick=alert(1)}\n", None);
        assert!(
            !out.contains("onclick="),
            "attribute breakout leaked: {out}"
        );
        let out = render("# Hi {#\"}\n", None);
        assert!(out.contains("<h1 id=\"hi\""), "slug fallback: {out}");
    }

    #[test]
    fn render_emits_source_line_on_top_level_blocks() {
        // D9: top-level blocks carry data-source-line (1-based) for scroll
        // sync; nested blocks (list items, blockquote bodies) do not.
        let out = render("para\n\n## Head\n\n- item\n", None);
        assert!(out.contains("<p data-source-line=\"1\">"), "{out}");
        assert!(
            out.contains("<h2 id=\"head\" data-source-line=\"3\">"),
            "{out}"
        );
        assert!(out.contains("<ul data-source-line=\"5\">"), "{out}");
        // The list item's implicit paragraph is nested, so not annotated.
        assert!(!out.contains("<li><p"), "{out}");
    }

    #[test]
    fn render_nested_block_has_no_source_line() {
        // A paragraph inside a blockquote is depth>0 → no data-source-line;
        // only the blockquote itself is annotated.
        let out = render("> quoted paragraph\n", None);
        assert!(out.contains("<blockquote data-source-line=\"1\">"), "{out}");
        assert!(!out.contains("<p data-source-line"), "{out}");
    }

    #[test]
    fn render_autolink_angle_bracket_is_clickable() {
        // pulldown-cmark 0.12.2 has no GFM bare-URL autolink option, but
        // CommonMark angle-bracket autolinks work with no options at all.
        let out = render("Visit <https://example.com> today.\n", None);
        assert!(
            out.contains("href=\"https://example.com\""),
            "angle-bracket autolink not rendered as a link: {out}"
        );
    }

    #[test]
    fn render_inline_math_in_table_issue_one() {
        let md = "\
| Formula |
| --- |
| $f(n) = h(n)$ |
| $f(n) = g(n)$ |
| $f(n) = g(n) + h(n)$ |
| $f(n) = g(n) + W \\cdot h(n), \\quad (W > 1)$ |
";
        let out = render(md, None);
        assert_eq!(out.matches("<math display=\"inline\">").count(), 4, "{out}");
        assert!(!out.contains("md-math-error"), "{out}");
        assert!(!out.contains("$f(n)"), "raw dollar syntax leaked: {out}");
    }

    #[test]
    fn render_display_math_single_and_multiline() {
        let single = render("$$E = mc^2$$\n", None);
        assert!(
            single.contains("<p data-source-line=\"1\"><span class=\"md-math md-math-display\"><math display=\"block\">"),
            "{single}"
        );
        // Never emit a block <div> inside <p> (HTML5 would implicitly close <p>).
        assert!(!single.contains("<div"), "{single}");

        let multi = render("$$\n\\sum_{i=1}^{n} i = \\frac{n(n+1)}{2}\n$$\n", None);
        assert!(multi.contains("<math display=\"block\">"), "{multi}");
        assert!(!multi.contains("md-math-error"), "{multi}");
    }

    #[test]
    fn render_fenced_math_block_renders_math_while_latex_stays_code() {
        let math_fence = render("```math\nE = mc^2\n```\n", None);
        assert!(
            math_fence.contains("<div class=\"md-math md-math-display\" data-source-line=\"1\"><math display=\"block\">"),
            "{math_fence}"
        );
        assert!(!math_fence.contains("class=\"codeblock\""), "{math_fence}");

        let latex_fence = render("```latex\nE = mc^2\n```\n", None);
        assert!(latex_fence.contains("class=\"codeblock\""), "{latex_fence}");
        assert!(!latex_fence.contains("<math"), "{latex_fence}");
    }

    #[test]
    fn render_currency_and_escaped_dollars_are_not_math() {
        let out = render("It costs $5 and $10, or $5.00, and \\$a + b\\$.\n", None);
        assert!(!out.contains("<math"), "currency triggered math: {out}");
        assert!(out.contains("$5 and $10"), "{out}");
        assert!(out.contains("$a + b$"), "{out}");
    }

    #[test]
    fn render_math_in_heading_and_image_alt() {
        let heading = render("# Energy $E = mc^2$\n", None);
        assert!(heading.contains("<h1 id=\"energy-e-mc-2\""), "{heading}");
        assert!(heading.contains("<math display=\"inline\">"), "{heading}");

        let img = render("![$a + b$](pic.png)\n", None);
        assert!(img.contains("alt=\"a + b\""), "{img}");
        assert!(!img.contains("<math"), "math tag leaked into alt: {img}");
    }

    #[test]
    fn render_math_invalid_and_hostile_input_stays_safe() {
        let out = render(
            "$\\bad</mtext></merror><img src=x onerror=alert(1)>$\n",
            None,
        );
        assert!(out.contains("md-math-error"), "{out}");
        assert!(!out.contains("<img"), "XSS leaked: {out}");
        assert!(!out.contains("<merror"), "merror leaked: {out}");
    }
}
