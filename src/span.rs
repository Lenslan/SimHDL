use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FileId(pub usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Span {
    pub file: FileId,
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(file: FileId, start: usize, end: usize) -> Self {
        Self { file, start, end }
    }

    pub fn merge(self, other: Span) -> Span {
        debug_assert_eq!(self.file, other.file);
        Span {
            file: self.file,
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SourceFile {
    pub id: FileId,
    pub path: PathBuf,
    pub src: String,
    line_starts: Vec<usize>,
}

impl SourceFile {
    pub fn new(id: FileId, path: PathBuf, src: String) -> Self {
        let mut line_starts = vec![0];
        for (idx, b) in src.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            id,
            path,
            src,
            line_starts,
        }
    }

    /// Returns 1-based (line, column) for a byte offset, counting columns by UTF-8 characters.
    pub fn line_col(&self, offset: usize) -> (usize, usize) {
        let mut clamped = offset.min(self.src.len());
        while clamped > 0 && !self.src.is_char_boundary(clamped) {
            clamped -= 1;
        }
        let line_idx = match self.line_starts.binary_search(&clamped) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let col = self.src[line_start..clamped].chars().count() + 1;
        (line_idx + 1, col)
    }

    /// Returns the text of a 1-based line without trailing `\r` or `\n`.
    pub fn line_text(&self, line_1based: usize) -> &str {
        if line_1based == 0 || line_1based > self.line_starts.len() {
            return "";
        }
        let start = self.line_starts[line_1based - 1];
        let end = if line_1based < self.line_starts.len() {
            self.line_starts[line_1based]
        } else {
            self.src.len()
        };
        self.src[start..end].trim_end_matches(&['\r', '\n'][..])
    }
}

#[derive(Debug, Default)]
pub struct SourceMap {
    files: Vec<SourceFile>,
}

impl SourceMap {
    pub fn new() -> Self {
        Self { files: Vec::new() }
    }

    pub fn add_file(&mut self, path: impl Into<PathBuf>, src: impl Into<String>) -> FileId {
        let id = FileId(self.files.len());
        self.files.push(SourceFile::new(id, path.into(), src.into()));
        id
    }

    pub fn get(&self, id: FileId) -> &SourceFile {
        &self.files[id.0]
    }

    pub fn try_get(&self, id: FileId) -> Option<&SourceFile> {
        self.files.get(id.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_col_and_line_text_work_across_lines() {
        let mut sm = SourceMap::new();
        let fid = sm.add_file("test.shdl", "module Foo {\n    reg a: Bool;\n}\n");
        let f = sm.get(fid);
        assert_eq!(f.line_col(0), (1, 1));
        assert_eq!(f.line_col(13), (2, 1));
        assert_eq!(f.line_col(17), (2, 5));
        assert_eq!(f.line_text(1), "module Foo {");
        assert_eq!(f.line_text(2), "    reg a: Bool;");
        assert_eq!(f.line_text(3), "}");
        assert_eq!(f.line_text(0), "");
        assert_eq!(f.line_text(99), "");
    }

    #[test]
    fn handles_crlf_and_multibyte_chinese_comments() {
        let mut sm = SourceMap::new();
        let src = "// 计数器模块\r\nreg cnt: UInt<8>; // 计数\r\n";
        let fid = sm.add_file("cn.shdl", src);
        let f = sm.get(fid);

        assert_eq!(f.line_text(1), "// 计数器模块");
        assert_eq!(f.line_text(2), "reg cnt: UInt<8>; // 计数");

        // Column of "计" is 4 (after "// "), column of "器" is 6
        let ji_offset = src.find('计').unwrap();
        assert_eq!(f.line_col(ji_offset), (1, 4));
        // Non-boundary byte inside UTF-8 char falls back cleanly without panic
        assert_eq!(f.line_col(ji_offset + 1), (1, 4));

        // Second line starts right after "\r\n"
        let reg_offset = src.find("reg").unwrap();
        assert_eq!(f.line_col(reg_offset), (2, 1));
        let cnt_offset = src.find("cnt").unwrap();
        assert_eq!(f.line_col(cnt_offset), (2, 5));

        // Past-EOF offset clamps cleanly
        assert_eq!(f.line_col(src.len() + 100), (3, 1));
    }

    #[test]
    fn span_merge_combines_bounds() {
        let fid = FileId(0);
        let a = Span::new(fid, 10, 15);
        let b = Span::new(fid, 4, 22);
        assert_eq!(a.merge(b), Span::new(fid, 4, 22));
    }

    #[test]
    fn handles_empty_source_file_and_try_get() {
        let mut sm = SourceMap::new();
        assert!(sm.try_get(FileId(0)).is_none());

        let fid = sm.add_file("empty.shdl", "");
        let f = sm.try_get(fid).expect("file should exist");
        assert_eq!(f.line_col(0), (1, 1));
        assert_eq!(f.line_col(10), (1, 1));
        assert_eq!(f.line_text(1), "");
        assert!(sm.try_get(FileId(1)).is_none());
    }
}
