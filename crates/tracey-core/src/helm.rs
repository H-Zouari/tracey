//! Helm templates: which files they are, and what the Go template grammar finds in them.

use crate::positions::Comment;
use arborium_tree_sitter::{Language, Node, Parser, Point, Range};
use std::path::Path;

thread_local! {
    static PARSER: std::cell::RefCell<Parser> = std::cell::RefCell::new({
        let mut parser = Parser::new();
        let language: Language = helm_schema_template_grammar::go_template::language().into();
        parser
            .set_language(&language)
            .expect("Failed to load the Go template grammar");
        parser
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateKind {
    Yaml,
    Tpl,
}

impl TemplateKind {
    fn of_path(path: &Path) -> Option<Self> {
        match path.extension().and_then(|ext| ext.to_str()) {
            Some("tpl") => Some(Self::Tpl),
            Some("yaml" | "yml")
                if path
                    .ancestors()
                    .skip(1)
                    .any(|folder| folder.file_name().is_some_and(|name| name == "templates")) =>
            {
                Some(Self::Yaml)
            }
            _ => None,
        }
    }
}

pub(crate) struct HelmTemplate {
    pub(crate) comments: Vec<Comment>,
    pub(crate) yaml: Vec<Range>,
}

impl HelmTemplate {
    /// `None` when the file at `path` is no Helm template.
    pub(crate) fn parse(path: &Path, source: &str) -> Option<Self> {
        let kind = TemplateKind::of_path(path)?;
        let tree = PARSER.with_borrow_mut(|parser| {
            parser
                .parse(source, None)
                .expect("a parser with a language and no cancellation always returns a tree")
        });
        let mut comments = Vec::new();
        let mut text = TextBetweenActions::new();
        let mut cursor = tree.root_node().walk();
        loop {
            let node = cursor.node();
            if node.kind() == "comment" {
                comments.push(Comment::of_node(&node));
            } else if node.child_count() == 0 {
                text.read(&node);
            }
            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    let yaml = match kind {
                        TemplateKind::Yaml => text.finish(source),
                        TemplateKind::Tpl => Vec::new(),
                    };
                    return Some(Self { comments, yaml });
                }
            }
        }
    }
}

enum Position {
    InText { start: usize, start_point: Point },
    InAction,
}

struct TextBetweenActions {
    position: Position,
    ranges: Vec<Range>,
}

impl TextBetweenActions {
    fn new() -> Self {
        Self {
            position: Position::InText {
                start: 0,
                start_point: Point::new(0, 0),
            },
            ranges: Vec::new(),
        }
    }

    fn read(&mut self, token: &Node) {
        match (&self.position, token.kind()) {
            (Position::InText { start, start_point }, "{{" | "{{-") => {
                self.push(*start, *start_point, token.start_byte(), token.start_position());
                self.position = Position::InAction;
            }
            (Position::InAction, "}}" | "-}}") => {
                self.position = Position::InText {
                    start: token.end_byte(),
                    start_point: token.end_position(),
                };
            }
            _ => {}
        }
    }

    fn finish(mut self, source: &str) -> Vec<Range> {
        if let Position::InText { start, start_point } = self.position {
            self.push(start, start_point, source.len(), end_point(source));
        }
        self.ranges
    }

    fn push(&mut self, start_byte: usize, start_point: Point, end_byte: usize, end_point: Point) {
        if start_byte < end_byte {
            self.ranges.push(Range {
                start_byte,
                end_byte,
                start_point,
                end_point,
            });
        }
    }
}

fn end_point(source: &str) -> Point {
    let last_line_start = source.rfind('\n').map_or(0, |newline| newline + 1);
    Point::new(source.matches('\n').count(), source.len() - last_line_start)
}
