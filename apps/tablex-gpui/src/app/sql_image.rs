//! The selected SQL of the editor as a picture ("Copy as Image", "Save as Image"): the text coloured the way the
//! editor colours it, in the theme on screen. The colours come from the editor's own highlighter and highlight theme
//! (`SyntaxHighlighter` with the "sql" grammar), the picture is an SVG rasterised by the diagram export's `rasterize`
//! (resvg), on the background executor.

use super::*;
use gpui_component::highlighter::SyntaxHighlighter;
use std::fmt::Write as _;
use std::ops::Range;

/// Largest selection made into a picture, in bytes, lines and columns (a picture of a page of SQL is a screenshot, not
/// an export of a script).
const MAX_BYTES: usize = 64 * 1024;
const MAX_LINES: usize = 400;
const MAX_COLUMNS: usize = 240;

const FONT_SIZE: f32 = 13.0;
const LINE_HEIGHT: f32 = 19.0;
/// The advance of one character of the monospaced font at `FONT_SIZE` (0.6 em).
const CHAR_WIDTH: f32 = 7.8;
const PADDING: f32 = 14.0;

pub type Rgb = [u8; 3];

/// A part of the text with its own look.
#[derive(Debug, Clone, PartialEq)]
pub(in crate::app) struct Run {
    pub range: Range<usize>,
    pub color: Option<Rgb>,
    pub bold: bool,
    pub italic: bool,
}

/// The theme the picture is made in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) struct CodeStyle {
    pub background: Rgb,
    pub text: Rgb,
}

fn hex(color: Rgb) -> String {
    format!("#{:02x}{:02x}{:02x}", color[0], color[1], color[2])
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            // What XML 1.0 cannot hold is shown as a space rather than refused: a picture of text is for looking at.
            c if c.is_control() || c == '\u{fffe}' || c == '\u{ffff}' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

/// The SVG of `text` with `runs` (later runs win where they overlap): a line of text per line, tabs as four spaces, and
/// its size in pixels.
pub(in crate::app) fn code_svg(text: &str, runs: &[Run], style: &CodeStyle) -> Result<(String, f32, f32), String> {
    if text.len() > MAX_BYTES {
        return Err(t!("editor.image_too_large").into_owned());
    }
    // The look of every byte: an index into `runs`.
    let mut look: Vec<Option<usize>> = vec![None; text.len()];
    for (index, run) in runs.iter().enumerate() {
        for slot in look.get_mut(run.range.clone()).into_iter().flatten() {
            *slot = Some(index);
        }
    }
    let lines: Vec<(usize, &str)> = {
        let mut offset = 0;
        text.split('\n')
            .map(|line| {
                let start = offset;
                offset += line.len() + 1;
                (start, line.strip_suffix('\r').unwrap_or(line))
            })
            .collect()
    };
    if lines.len() > MAX_LINES {
        return Err(t!("editor.image_too_large").into_owned());
    }
    let mut body = String::new();
    let mut columns = 0usize;
    for (row, (start, line)) in lines.iter().enumerate() {
        let baseline = PADDING + row as f32 * LINE_HEIGHT + FONT_SIZE + 1.0;
        let _ = write!(body, "<text x=\"{PADDING}\" y=\"{baseline}\" xml:space=\"preserve\">");
        // Consecutive characters of one look share a tspan.
        let mut pending = String::new();
        let mut current: Option<Option<usize>> = None;
        let mut column = 0usize;
        let flush = |body: &mut String, pending: &mut String, look: Option<Option<usize>>| {
            if pending.is_empty() {
                return;
            }
            match look.flatten().map(|index| &runs[index]) {
                Some(run) => {
                    let color = hex(run.color.unwrap_or(style.text));
                    let _ = write!(
                        body,
                        "<tspan fill=\"{color}\"{}{}>{}</tspan>",
                        if run.bold { " font-weight=\"bold\"" } else { "" },
                        if run.italic { " font-style=\"italic\"" } else { "" },
                        escape(pending)
                    );
                }
                None => {
                    let _ = write!(body, "<tspan>{}</tspan>", escape(pending));
                }
            }
            pending.clear();
        };
        for (at, character) in line.char_indices() {
            let this = look.get(start + at).copied().flatten();
            if current != Some(this) {
                flush(&mut body, &mut pending, current);
                current = Some(this);
            }
            if character == '\t' {
                pending.push_str("    ");
                column += 4;
            } else {
                pending.push(character);
                column += 1;
            }
        }
        flush(&mut body, &mut pending, current);
        body.push_str("</text>\n");
        columns = columns.max(column);
    }
    if columns > MAX_COLUMNS {
        return Err(t!("editor.image_too_large").into_owned());
    }
    let width = columns as f32 * CHAR_WIDTH + 2.0 * PADDING;
    let height = lines.len() as f32 * LINE_HEIGHT + 2.0 * PADDING;
    let svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">\n\
         <rect width=\"100%\" height=\"100%\" rx=\"6\" fill=\"{}\"/>\n\
         <g font-family=\"Menlo, Consolas, 'DejaVu Sans Mono', 'Liberation Mono', monospace\" font-size=\"{FONT_SIZE}\" fill=\"{}\">\n{body}</g>\n</svg>",
        hex(style.background),
        hex(style.text)
    );
    Ok((svg, width, height))
}

/// What the picture is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::app) enum ImageTarget {
    Clipboard,
    File,
}

impl AppRoot {
    /// The SQL the active editor has selected, as a picture: to the clipboard, or to a PNG file the user names.
    pub(in crate::app) fn editor_selection_as_image(&mut self, target: ImageTarget, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_component::WindowExt as _;
        let Some(tab) = self.workspace.active_tab().filter(|tab| super::assistant::is_sql_editor(tab)).cloned() else { return };
        let Some(editor) = self.query_editors.by_tab.get(&tab.id) else { return };
        let editor = editor.read(cx);
        let selected = editor.selected_range();
        let text = editor.value();
        let Some(selection) = text.get(selected.start..selected.end).filter(|selection| !selection.trim().is_empty()).map(str::to_owned) else {
            window.push_notification(t!("editor.image_needs_selection").into_owned(), cx);
            return;
        };
        let highlight = gpui_component::theme::Theme::global(cx).highlight_theme.clone();
        let mut highlighter = SyntaxHighlighter::new("sql");
        highlighter.update(None, &gpui_component::Rope::from(selection.as_str()), None);
        let runs: Vec<Run> = highlighter
            .styles(&(0..selection.len()), &*highlight)
            .into_iter()
            .map(|(range, style)| Run {
                range,
                color: style.color.map(|color| rgb(gpui::Rgba::from(color))),
                bold: style.font_weight.is_some_and(|weight| weight.0 >= 600.0),
                italic: style.font_style == Some(gpui::FontStyle::Italic),
            })
            .collect();
        let style = CodeStyle { background: rgb(theme::background()), text: rgb(theme::text()) };
        let (svg, ..) = match code_svg(&selection, &runs, &style) {
            Ok(drawn) => drawn,
            Err(error) => {
                window.push_notification(error, cx);
                return;
            }
        };
        cx.spawn(async move |this, cx| {
            let png = cx.background_executor().spawn(async move { super::results::diagram::export::rasterize(&svg).map_err(|error| error.to_string()) }).await;
            let _ = this.update(cx, |this, cx| match png {
                Ok(png) if target == ImageTarget::Clipboard => {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_image(&gpui::Image::from_bytes(gpui::ImageFormat::Png, png)));
                }
                Ok(png) => this.save_png_with_prompt(Arc::new(png), "query.png", None, cx),
                Err(error) => this.report_error(Area::Export, None, &error),
            });
        })
        .detach();
    }
}

fn rgb(color: gpui::Rgba) -> Rgb {
    let byte = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    [byte(color.r), byte(color.g), byte(color.b)]
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLE: CodeStyle = CodeStyle { background: [20, 24, 30], text: [230, 233, 238] };

    fn run(range: Range<usize>, color: Rgb) -> Run {
        Run { range, color: Some(color), bold: false, italic: false }
    }

    #[test]
    fn the_runs_colour_the_text_line_by_line_and_the_rest_keeps_the_text_colour() {
        let text = "SELECT 'a<b'\n\tFROM t";
        let runs = [run(0..6, [1, 2, 3]), run(7..13, [4, 5, 6]), Run { range: 14..18, color: Some([7, 8, 9]), bold: true, italic: true }];
        let (svg, width, height) = code_svg(text, &runs, &STYLE).unwrap();
        assert!(svg.contains("<tspan fill=\"#010203\">SELECT</tspan><tspan> </tspan><tspan fill=\"#040506\">'a&lt;b'</tspan>"), "{svg}");
        // A tab is four spaces; FROM is bold and italic.
        assert!(svg.contains("<tspan>    </tspan><tspan fill=\"#070809\" font-weight=\"bold\" font-style=\"italic\">FROM</tspan>"), "{svg}");
        assert!(svg.contains("fill=\"#14181e\"") && svg.contains("fill=\"#e6e9ee\""), "the theme's background and text");
        // 12 columns on the wider line (the tab is four), two lines, a margin all round.
        assert_eq!((width, height), (12.0 * 7.8 + 28.0, 2.0 * 19.0 + 28.0));
        assert!(svg.contains("xml:space=\"preserve\""));
    }

    #[test]
    fn a_later_run_wins_where_runs_overlap_and_markup_is_escaped() {
        let (svg, ..) = code_svg("a & b", &[run(0..5, [1, 1, 1]), run(2..3, [9, 9, 9])], &STYLE).unwrap();
        assert!(svg.contains("<tspan fill=\"#010101\">a </tspan><tspan fill=\"#090909\">&amp;</tspan><tspan fill=\"#010101\"> b</tspan>"), "{svg}");
        // Control characters do not break the XML; a carriage return ends no line twice.
        let (svg, ..) = code_svg("a\u{1}b\r\nc", &[], &STYLE).unwrap();
        assert!(svg.contains("a b") && !svg.contains('\u{1}') && !svg.contains('\r'), "{svg:?}");
        assert_eq!(svg.matches("<text ").count(), 2);
    }

    #[test]
    fn a_selection_too_big_for_a_picture_is_refused() {
        assert!(code_svg(&"x\n".repeat(401), &[], &STYLE).is_err());
        assert!(code_svg(&"x".repeat(241), &[], &STYLE).is_err());
        assert!(code_svg(&"x".repeat(MAX_BYTES + 1), &[], &STYLE).is_err());
        assert!(code_svg(&"x".repeat(240), &[], &STYLE).is_ok());
    }

    #[test]
    fn the_picture_rasterises_to_a_png_of_its_size() {
        let (svg, width, height) = code_svg("SELECT 1;\nSELECT 2;", &[run(0..6, [200, 50, 50])], &STYLE).unwrap();
        let png = super::super::results::diagram::export::rasterize(&svg).unwrap();
        let image = image::load_from_memory(&png).unwrap().to_rgba8();
        // At the diagram export's scale (2x).
        assert_eq!((image.width(), image.height()), ((width * 2.0).ceil() as u32, (height * 2.0).ceil() as u32));
        // The corner is the theme's background.
        assert_eq!(&image.get_pixel(image.width() / 2, image.height() - 2).0[..3], &STYLE.background);
    }
}
