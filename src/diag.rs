use crate::span::{SourceMap, Span};
use std::fmt::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone)]
pub struct Label {
    pub span: Span,
    pub message: String,
    pub primary: bool,
}

#[derive(Debug, Clone)]
pub struct Diagnostic {
    pub code: &'static str,
    pub severity: Severity,
    pub message: String,
    pub labels: Vec<Label>,
    pub note: Option<String>,
}

impl Diagnostic {
    fn new(
        severity: Severity,
        code: &'static str,
        message: impl Into<String>,
        span: Span,
    ) -> Self {
        Self {
            code,
            severity,
            message: message.into(),
            labels: vec![Label {
                span,
                message: String::new(),
                primary: true,
            }],
            note: None,
        }
    }

    pub fn error(code: &'static str, message: impl Into<String>, span: Span) -> Self {
        Self::new(Severity::Error, code, message, span)
    }

    pub fn warning(code: &'static str, message: impl Into<String>, span: Span) -> Self {
        Self::new(Severity::Warning, code, message, span)
    }

    pub fn with_primary_label(mut self, msg: impl Into<String>) -> Self {
        if let Some(first) = self.labels.first_mut() {
            first.message = msg.into();
        }
        self
    }

    pub fn with_secondary_label(mut self, span: Span, msg: impl Into<String>) -> Self {
        self.labels.push(Label {
            span,
            message: msg.into(),
            primary: false,
        });
        self
    }

    pub fn with_note(mut self, note: impl Into<String>) -> Self {
        self.note = Some(note.into());
        self
    }

    pub fn render(&self, sm: &SourceMap) -> String {
        let mut out = String::new();
        let sev = match self.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        let _ = writeln!(out, "{sev}[{}]: {}", self.code, self.message);
        for label in &self.labels {
            let Some(file) = sm.try_get(label.span.file) else {
                if !label.message.is_empty() {
                    let _ = writeln!(out, "  = label: {}", label.message);
                }
                continue;
            };
            let (line, col) = file.line_col(label.span.start);
            let line_text = file.line_text(line);
            let line_char_len = line_text.chars().count();
            let max_width = line_char_len.saturating_sub(col.saturating_sub(1)).max(1);
            let width = if label.span.end <= label.span.start {
                1
            } else {
                let (end_line, end_col) = file.line_col(label.span.end);
                if end_line > line {
                    max_width
                } else {
                    end_col.saturating_sub(col).min(max_width).max(1)
                }
            };
            let line_str = line.to_string();
            let pad = " ".repeat(line_str.len());
            let marker = if label.primary { '^' } else { '-' };
            let _ = writeln!(out, "{pad} --> {}:{}:{}", file.path.display(), line, col);
            let _ = writeln!(out, "{pad} |");
            let _ = writeln!(out, "{line_str} | {line_text}");
            let caret_pad = " ".repeat(col.saturating_sub(1));
            let carets: String = std::iter::repeat_n(marker, width).collect();
            if label.message.is_empty() {
                let _ = writeln!(out, "{pad} | {caret_pad}{carets}");
            } else {
                let _ = writeln!(out, "{pad} | {caret_pad}{carets} {}", label.message);
            }
        }
        if let Some(note) = &self.note {
            let _ = writeln!(out, "  = note: {note}");
        }
        out
    }
}

#[derive(Debug, Default)]
pub struct DiagnosticBag {
    items: Vec<Diagnostic>,
}

impl DiagnosticBag {
    pub fn new() -> Self {
        Self { items: Vec::new() }
    }

    pub fn push(&mut self, d: Diagnostic) {
        self.items.push(d);
    }

    pub fn has_errors(&self) -> bool {
        self.items.iter().any(|d| d.severity == Severity::Error)
    }

    pub fn items(&self) -> &[Diagnostic] {
        &self.items
    }

    pub fn errors(&self) -> impl Iterator<Item = &Diagnostic> {
        self.items.iter().filter(|d| d.severity == Severity::Error)
    }

    pub fn render_all(&self, sm: &SourceMap) -> String {
        self.items
            .iter()
            .map(|d| d.render(sm))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_dual_span_multi_driver_diagnostic() {
        let mut sm = SourceMap::new();
        let fid = sm.add_file("demo.shdl", "area a { x = 1; }\narea b { x = 2; }\n");
        let d = Diagnostic::error("E201", "multiple drivers for signal `x`", Span::new(fid, 27, 28))
            .with_primary_label("second driver here")
            .with_secondary_label(Span::new(fid, 9, 10), "first driver here")
            .with_note("a signal may only be driven by one logic block");
        let text = d.render(&sm);
        assert!(text.contains("error[E201]: multiple drivers for signal `x`"));
        assert!(text.contains("demo.shdl:2:10"));
        assert!(text.contains("demo.shdl:1:10"));
        assert!(text.contains("^ second driver here"));
        assert!(text.contains("- first driver here"));
        assert!(text.contains("= note: a signal may only be driven by one logic block"));
    }

    #[test]
    fn renders_warning_and_bag_helpers_and_multiline_span() {
        let mut sm = SourceMap::new();
        let src = "area mix {\n    a = 1;\n    b = 2;\n}\n";
        let fid = sm.add_file("warn.shdl", src);
        let multi_span = Span::new(fid, 0, src.len() - 1);
        let w = Diagnostic::warning(
            "W601",
            "area mixes reset and non-reset registers",
            multi_span,
        )
        .with_primary_label("will be split into separate always blocks");

        let mut bag = DiagnosticBag::new();
        bag.push(w);
        assert!(!bag.has_errors());
        assert_eq!(bag.items().len(), 1);
        assert_eq!(bag.errors().count(), 0);

        let rendered = bag.render_all(&sm);
        assert!(rendered.contains("warning[W601]: area mixes reset and non-reset registers"));
        assert!(rendered.contains("warn.shdl:1:1"));
        // Line 1 is "area mix {" (10 chars), so multiline span clamps to 10 carets.
        assert!(rendered.contains("^^^^^^^^^^ will be split into separate always blocks"));
    }

    #[test]
    fn renders_gracefully_with_empty_source_map_and_invalid_file_id() {
        let sm = SourceMap::new();
        let d = Diagnostic::error("E000", "failed to open entry file", Span::default())
            .with_primary_label("file not found: missing.shdl")
            .with_secondary_label(Span::new(crate::span::FileId(99), 0, 1), "");
        let text = d.render(&sm);
        assert!(text.contains("error[E000]: failed to open entry file"));
        assert!(text.contains("  = label: file not found: missing.shdl"));
        assert!(!text.contains("-->"));
    }

    #[test]
    fn renders_empty_source_file_and_inverted_or_zero_width_spans() {
        let mut sm = SourceMap::new();
        let empty_fid = sm.add_file("empty.shdl", "");
        let d_empty = Diagnostic::error("E002", "unexpected end of file", Span::new(empty_fid, 0, 0))
            .with_primary_label("expected module");
        let empty_text = d_empty.render(&sm);
        assert!(empty_text.contains("empty.shdl:1:1"));
        assert!(empty_text.contains("^ expected module"));

        let fid = sm.add_file("inv.shdl", "wire a: Bool;\n");
        let d_inv = Diagnostic::error("E003", "bad span", Span::new(fid, 5, 2))
            .with_primary_label("inverted span")
            .with_secondary_label(Span::new(fid, 5, 5), "zero width");
        let inv_text = d_inv.render(&sm);
        assert!(inv_text.contains("inv.shdl:1:6"));
        assert!(inv_text.contains("     ^ inverted span"));
        assert!(inv_text.contains("     - zero width"));
    }
}
