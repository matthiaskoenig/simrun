//! YAML written as python's `yaml.dump` writes it with the `SafeDumper` of
//! `PyYAML` whose sequences are indented below their key (`_IndentedDumper` of
//! `simrun.workflow`): block collections, an empty one in flow style, the keys
//! in their order, a line width of 80 and no unicode (`allow_unicode=False`).
//!
//! The emitter is a port of the one of `PyYAML` (`yaml/emitter.py`) for the
//! nodes the safe representer makes of python's data: the same analysis of a
//! scalar, the same choice of its style (plain, single or double quoted, a
//! literal block) and the same writers, which fold a long scalar at a space past
//! the width. A text is represented as the dumper of `simrun.workflow` does: a
//! text of several lines as a literal block.

use std::fmt::Write;

use crate::pyfmt::repr_float;
use crate::value::Value;

use super::{CORE, resolve};

const BEST_INDENT: usize = 2;
const BEST_WIDTH: usize = 80;

/// A node as the safe representer of `PyYAML` makes it.
enum Node {
    Scalar {
        text: String,
        tag: &'static str,
        style: Option<Style>,
    },
    Seq(Vec<Node>),
    Map(Vec<(Node, Node)>),
}

/// `SafeRepresenter.represent_float`.
fn represent_float(value: f64) -> String {
    if value.is_nan() {
        return ".nan".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 { ".inf" } else { "-.inf" }.to_owned();
    }
    let text = repr_float(value).to_lowercase();
    if !text.contains('.') && text.contains('e') {
        text.replacen('e', ".0e", 1)
    } else {
        text
    }
}

/// The style the dumper of `simrun.workflow` asks for a text.
fn text_style(text: &str) -> Option<Style> {
    text.contains('\n').then_some(Style::Literal)
}

fn represent(value: &Value) -> Node {
    let scalar = |text: String, tag| Node::Scalar {
        text,
        tag,
        style: None,
    };
    match value {
        Value::Null => scalar("null".to_owned(), "null"),
        Value::Bool(b) => scalar(if *b { "true" } else { "false" }.to_owned(), "bool"),
        Value::Int(i) => scalar(i.to_string(), "int"),
        Value::Float(f) => scalar(represent_float(*f), "float"),
        // a timestamp is written as its text, as the json dump of a model writes it
        Value::Str(s) | Value::Timestamp(s) => Node::Scalar {
            text: s.clone(),
            tag: "str",
            style: text_style(s),
        },
        Value::List(items) => Node::Seq(items.iter().map(represent).collect()),
        Value::Map(map) => Node::Map(
            map.iter()
                .map(|(k, v)| (represent(k), represent(v)))
                .collect(),
        ),
    }
}

/// `ScalarAnalysis` of `PyYAML`.
#[allow(clippy::struct_excessive_bools)]
struct Analysis {
    empty: bool,
    multiline: bool,
    allow_flow_plain: bool,
    allow_block_plain: bool,
    allow_single_quoted: bool,
    allow_block: bool,
}

fn is_break(c: char) -> bool {
    matches!(c, '\n' | '\u{85}' | '\u{2028}' | '\u{2029}')
}

fn is_space_or_break(c: char) -> bool {
    matches!(c, '\0' | ' ' | '\t' | '\r') || is_break(c)
}

/// `Emitter.analyze_scalar`.
fn analyze(text: &[char]) -> Analysis {
    if text.is_empty() {
        return Analysis {
            empty: true,
            multiline: false,
            allow_flow_plain: false,
            allow_block_plain: true,
            allow_single_quoted: true,
            allow_block: false,
        };
    }
    let mut block_indicators = false;
    let mut flow_indicators = false;
    let mut line_breaks = false;
    let mut special_characters = false;
    let mut leading_space = false;
    let mut leading_break = false;
    let mut trailing_space = false;
    let mut trailing_break = false;
    let mut break_space = false;
    let mut space_break = false;
    let starts = |prefix: &str| text.iter().take(3).copied().eq(prefix.chars());
    if starts("---") || starts("...") {
        block_indicators = true;
        flow_indicators = true;
    }
    let mut preceded_by_whitespace = true;
    let mut followed_by_whitespace = text.len() == 1 || is_space_or_break(text[1]);
    let mut previous_space = false;
    let mut previous_break = false;
    for (index, &ch) in text.iter().enumerate() {
        if index == 0 {
            if "#,[]{}&*!|>'\"%@`".contains(ch) {
                flow_indicators = true;
                block_indicators = true;
            }
            if ch == '?' || ch == ':' {
                flow_indicators = true;
                if followed_by_whitespace {
                    block_indicators = true;
                }
            }
            if ch == '-' && followed_by_whitespace {
                flow_indicators = true;
                block_indicators = true;
            }
        } else {
            if ",?[]{}".contains(ch) {
                flow_indicators = true;
            }
            if ch == ':' {
                flow_indicators = true;
                if followed_by_whitespace {
                    block_indicators = true;
                }
            }
            if ch == '#' && preceded_by_whitespace {
                flow_indicators = true;
                block_indicators = true;
            }
        }
        if is_break(ch) {
            line_breaks = true;
        }
        if !(ch == '\n' || (' '..='~').contains(&ch)) {
            // every other character is special without `allow_unicode`
            special_characters = true;
        }
        if ch == ' ' {
            if index == 0 {
                leading_space = true;
            }
            if index == text.len() - 1 {
                trailing_space = true;
            }
            if previous_break {
                break_space = true;
            }
            previous_space = true;
            previous_break = false;
        } else if is_break(ch) {
            if index == 0 {
                leading_break = true;
            }
            if index == text.len() - 1 {
                trailing_break = true;
            }
            if previous_space {
                space_break = true;
            }
            previous_space = false;
            previous_break = true;
        } else {
            previous_space = false;
            previous_break = false;
        }
        preceded_by_whitespace = is_space_or_break(ch);
        followed_by_whitespace = index + 2 >= text.len() || is_space_or_break(text[index + 2]);
    }
    let mut allow_flow_plain = true;
    let mut allow_block_plain = true;
    let mut allow_single_quoted = true;
    let mut allow_block = true;
    if leading_space || leading_break || trailing_space || trailing_break {
        allow_flow_plain = false;
        allow_block_plain = false;
    }
    if trailing_space {
        allow_block = false;
    }
    if break_space {
        allow_flow_plain = false;
        allow_block_plain = false;
        allow_single_quoted = false;
    }
    if space_break || special_characters {
        allow_flow_plain = false;
        allow_block_plain = false;
        allow_single_quoted = false;
        allow_block = false;
    }
    if line_breaks {
        allow_flow_plain = false;
        allow_block_plain = false;
    }
    if flow_indicators {
        allow_flow_plain = false;
    }
    if block_indicators {
        allow_block_plain = false;
    }
    Analysis {
        empty: false,
        multiline: line_breaks,
        allow_flow_plain,
        allow_block_plain,
        allow_single_quoted,
        allow_block,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Style {
    Plain,
    Single,
    Double,
    Literal,
}

/// The contexts of `Emitter.expect_node` which the writers read: the root of
/// the document and a simple key (a sequence and a mapping context change
/// nothing for the indented dumper).
#[derive(Clone, Copy, Default)]
struct Context {
    root: bool,
    simple_key: bool,
}

struct Emitter {
    out: String,
    indents: Vec<Option<usize>>,
    indent: Option<usize>,
    flow_level: usize,
    column: usize,
    whitespace: bool,
    indention: bool,
    open_ended: bool,
}

/// The text of a tag as `Emitter.prepare_tag` writes one of the core schema.
fn tag_text(tag: &str) -> String {
    format!("!!{tag}")
}

/// Whether a node is written as a simple key, `Emitter.check_simple_key`; the
/// length counts the tag, which the event of a node always has.
fn is_simple_key(node: &Node) -> bool {
    match node {
        Node::Scalar { text, tag, .. } => {
            let chars: Vec<char> = text.chars().collect();
            let analysis = analyze(&chars);
            tag_text(tag).chars().count() + chars.len() < 128
                && !analysis.empty
                && !analysis.multiline
        }
        Node::Seq(items) => items.is_empty(),
        Node::Map(pairs) => pairs.is_empty(),
    }
}

impl Emitter {
    fn new() -> Self {
        Self {
            out: String::new(),
            indents: Vec::new(),
            indent: None,
            flow_level: 0,
            column: 0,
            whitespace: true,
            indention: true,
            open_ended: false,
        }
    }

    fn increase_indent(&mut self, flow: bool) {
        // the indented dumper: a block sequence below a key is never indentless
        self.indents.push(self.indent);
        self.indent = Some(match self.indent {
            None if flow => BEST_INDENT,
            None => 0,
            Some(indent) => indent + BEST_INDENT,
        });
    }

    fn pop_indent(&mut self) {
        self.indent = self.indents.pop().flatten();
    }

    fn write(&mut self, data: &str) {
        self.column += data.chars().count();
        self.out.push_str(data);
    }

    fn write_indicator(
        &mut self,
        indicator: &str,
        need_whitespace: bool,
        whitespace: bool,
        indention: bool,
    ) {
        if !self.whitespace && need_whitespace {
            self.write(" ");
        }
        self.write(indicator);
        self.whitespace = whitespace;
        self.indention = self.indention && indention;
        self.open_ended = false;
    }

    fn write_indent(&mut self) {
        let indent = self.indent.unwrap_or(0);
        if !self.indention || self.column > indent || (self.column == indent && !self.whitespace) {
            self.write_line_break();
        }
        if self.column < indent {
            self.whitespace = true;
            let spaces = " ".repeat(indent - self.column);
            self.write(&spaces);
        }
    }

    fn write_line_break(&mut self) {
        self.whitespace = true;
        self.indention = true;
        self.column = 0;
        self.out.push('\n');
    }

    fn node(&mut self, node: &Node, context: Context) {
        match node {
            Node::Scalar { text, tag, style } => self.scalar(text, tag, *style, context),
            Node::Seq(items) => {
                if self.flow_level > 0 || items.is_empty() {
                    self.flow_sequence(items);
                } else {
                    self.block_sequence(items);
                }
            }
            Node::Map(pairs) => {
                if self.flow_level > 0 || pairs.is_empty() {
                    self.flow_mapping(pairs);
                } else {
                    self.block_mapping(pairs);
                }
            }
        }
    }

    fn scalar(&mut self, text: &str, tag: &str, requested: Option<Style>, context: Context) {
        let chars: Vec<char> = text.chars().collect();
        let analysis = analyze(&chars);
        // the tag the plain text resolves to and the one of a quoted text
        let plain_implicit = resolve(text, true, None) == format!("{CORE}{tag}");
        let quoted_implicit = tag == "str";
        let style = self.choose_style(&analysis, requested, plain_implicit, context);
        let implicit = if style == Style::Plain {
            plain_implicit
        } else {
            quoted_implicit
        };
        if !implicit {
            self.write_indicator(&tag_text(tag), true, false, false);
        }
        self.increase_indent(true);
        let split = !context.simple_key;
        match style {
            Style::Double => self.write_double_quoted(&chars, split),
            Style::Single => self.write_single_quoted(&chars, split),
            Style::Plain => self.write_plain(&chars, split, context.root),
            Style::Literal => self.write_literal(&chars),
        }
        self.pop_indent();
    }

    /// `Emitter.choose_scalar_style`.
    fn choose_style(
        &self,
        analysis: &Analysis,
        requested: Option<Style>,
        plain_implicit: bool,
        context: Context,
    ) -> Style {
        if requested == Some(Style::Double) {
            return Style::Double;
        }
        if requested.is_none()
            && plain_implicit
            && !(context.simple_key && (analysis.empty || analysis.multiline))
            && ((self.flow_level > 0 && analysis.allow_flow_plain)
                || (self.flow_level == 0 && analysis.allow_block_plain))
        {
            return Style::Plain;
        }
        if requested == Some(Style::Literal)
            && self.flow_level == 0
            && !context.simple_key
            && analysis.allow_block
        {
            return Style::Literal;
        }
        if matches!(requested, None | Some(Style::Single))
            && analysis.allow_single_quoted
            && !(context.simple_key && analysis.multiline)
        {
            return Style::Single;
        }
        Style::Double
    }

    fn flow_sequence(&mut self, items: &[Node]) {
        self.write_indicator("[", true, true, false);
        self.flow_level += 1;
        self.increase_indent(true);
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                self.write_indicator(",", false, false, false);
            }
            if self.column > BEST_WIDTH {
                self.write_indent();
            }
            self.node(item, Context::default());
        }
        self.pop_indent();
        self.flow_level -= 1;
        self.write_indicator("]", false, false, false);
    }

    fn flow_mapping(&mut self, pairs: &[(Node, Node)]) {
        self.write_indicator("{", true, true, false);
        self.flow_level += 1;
        self.increase_indent(true);
        let mapping = Context::default();
        for (i, (key, value)) in pairs.iter().enumerate() {
            if i > 0 {
                self.write_indicator(",", false, false, false);
            }
            if self.column > BEST_WIDTH {
                self.write_indent();
            }
            if is_simple_key(key) {
                self.node(
                    key,
                    Context {
                        simple_key: true,
                        ..mapping
                    },
                );
                self.write_indicator(":", false, false, false);
            } else {
                self.write_indicator("?", true, false, false);
                self.node(key, mapping);
                if self.column > BEST_WIDTH {
                    self.write_indent();
                }
                self.write_indicator(":", true, false, false);
            }
            self.node(value, mapping);
        }
        self.pop_indent();
        self.flow_level -= 1;
        self.write_indicator("}", false, false, false);
    }

    fn block_sequence(&mut self, items: &[Node]) {
        self.increase_indent(false);
        for item in items {
            self.write_indent();
            self.write_indicator("-", true, false, true);
            self.node(item, Context::default());
        }
        self.pop_indent();
    }

    fn block_mapping(&mut self, pairs: &[(Node, Node)]) {
        self.increase_indent(false);
        let mapping = Context::default();
        for (key, value) in pairs {
            self.write_indent();
            if is_simple_key(key) {
                self.node(
                    key,
                    Context {
                        simple_key: true,
                        ..mapping
                    },
                );
                self.write_indicator(":", false, false, false);
            } else {
                self.write_indicator("?", true, false, true);
                self.node(key, mapping);
                self.write_indent();
                self.write_indicator(":", true, false, true);
            }
            self.node(value, mapping);
        }
        self.pop_indent();
    }

    fn write_plain(&mut self, text: &[char], split: bool, root: bool) {
        if root {
            self.open_ended = true;
        }
        if text.is_empty() {
            return;
        }
        if !self.whitespace {
            self.write(" ");
        }
        self.whitespace = false;
        self.indention = false;
        let mut spaces = false;
        let mut start = 0;
        for end in 0..=text.len() {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end && self.column > BEST_WIDTH && split {
                        self.write_indent();
                        self.whitespace = false;
                        self.indention = false;
                    } else {
                        self.write(&text[start..end].iter().collect::<String>());
                    }
                    start = end;
                }
            } else if ch.is_none_or(|c| c == ' ' || is_break(c)) {
                // a plain scalar has no line breaks, see the analysis
                self.write(&text[start..end].iter().collect::<String>());
                start = end;
            }
            if let Some(c) = ch {
                spaces = c == ' ';
            }
        }
    }

    fn write_single_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("'", true, false, false);
        let mut spaces = false;
        let mut breaks = false;
        let mut start = 0;
        for end in 0..=text.len() {
            let ch = text.get(end).copied();
            if spaces {
                if ch != Some(' ') {
                    if start + 1 == end
                        && self.column > BEST_WIDTH
                        && split
                        && start != 0
                        && end != text.len()
                    {
                        self.write_indent();
                    } else {
                        self.write(&text[start..end].iter().collect::<String>());
                    }
                    start = end;
                }
            } else if breaks {
                if ch.is_none_or(|c| !is_break(c)) {
                    if text[start] == '\n' {
                        self.write_line_break();
                    }
                    for &br in &text[start..end] {
                        if br == '\n' {
                            self.write_line_break();
                        } else {
                            self.write_line_break_with(br);
                        }
                    }
                    self.write_indent();
                    start = end;
                }
            } else if ch.is_none_or(|c| c == ' ' || is_break(c) || c == '\'') && start < end {
                self.write(&text[start..end].iter().collect::<String>());
                start = end;
            }
            if ch == Some('\'') {
                self.write("''");
                start = end + 1;
            }
            if let Some(c) = ch {
                spaces = c == ' ';
                breaks = is_break(c);
            }
        }
        self.write_indicator("'", false, false, false);
    }

    /// `Emitter.write_literal`, which keeps no count of the columns of the text.
    fn write_literal(&mut self, text: &[char]) {
        let mut hints = String::new();
        if let (Some(&first), Some(&last)) = (text.first(), text.last()) {
            if first == ' ' || is_break(first) {
                hints.push_str(&BEST_INDENT.to_string());
            }
            if !is_break(last) {
                hints.push('-');
            } else if text.len() == 1 || is_break(text[text.len() - 2]) {
                hints.push('+');
            }
        }
        self.write_indicator(&format!("|{hints}"), true, false, false);
        if hints.ends_with('+') {
            self.open_ended = true;
        }
        self.write_line_break();
        let mut breaks = true;
        let mut start = 0;
        for end in 0..=text.len() {
            let ch = text.get(end).copied();
            if breaks {
                if ch.is_none_or(|c| !is_break(c)) {
                    for &br in &text[start..end] {
                        self.write_line_break_with(br);
                    }
                    if ch.is_some() {
                        self.write_indent();
                    }
                    start = end;
                }
            } else if ch.is_none_or(is_break) {
                self.out.extend(&text[start..end]);
                if ch.is_none() {
                    self.write_line_break();
                }
                start = end;
            }
            if let Some(c) = ch {
                breaks = is_break(c);
            }
        }
    }

    fn write_line_break_with(&mut self, br: char) {
        self.whitespace = true;
        self.indention = true;
        self.column = 0;
        self.out.push(br);
    }

    fn write_double_quoted(&mut self, text: &[char], split: bool) {
        self.write_indicator("\"", true, false, false);
        let mut start = 0;
        for end in 0..=text.len() {
            let ch = text.get(end).copied();
            let escaped = ch.is_none_or(|c| {
                "\"\\\u{85}\u{2028}\u{2029}\u{feff}".contains(c) || !(' '..='~').contains(&c)
            });
            if escaped {
                if start < end {
                    self.write(&text[start..end].iter().collect::<String>());
                    start = end;
                }
                if let Some(c) = ch {
                    let data = escape(c);
                    self.write(&data);
                    start = end + 1;
                }
            }
            if 0 < end
                && end + 1 < text.len()
                && (ch == Some(' ') || start >= end)
                && self.column + end.saturating_sub(start) > BEST_WIDTH
                && split
            {
                let mut data: String = text[start.min(end)..end].iter().collect();
                data.push('\\');
                if start < end {
                    start = end;
                }
                self.write(&data);
                self.write_indent();
                self.whitespace = false;
                self.indention = false;
                if text[start] == ' ' {
                    self.write("\\");
                }
            }
        }
        self.write_indicator("\"", false, false, false);
    }
}

/// The escape of a character in a double quoted scalar.
fn escape(c: char) -> String {
    let short = match c {
        '\0' => Some('0'),
        '\u{7}' => Some('a'),
        '\u{8}' => Some('b'),
        '\t' => Some('t'),
        '\n' => Some('n'),
        '\u{b}' => Some('v'),
        '\u{c}' => Some('f'),
        '\r' => Some('r'),
        '\u{1b}' => Some('e'),
        '"' => Some('"'),
        '\\' => Some('\\'),
        '\u{85}' => Some('N'),
        '\u{a0}' => Some('_'),
        '\u{2028}' => Some('L'),
        '\u{2029}' => Some('P'),
        _ => None,
    };
    let mut out = String::from("\\");
    let code = u32::from(c);
    match short {
        Some(s) => out.push(s),
        None if code <= 0xff => {
            let _ = write!(out, "x{code:02X}");
        }
        None if code <= 0xffff => {
            let _ = write!(out, "u{code:04X}");
        }
        None => {
            let _ = write!(out, "U{code:08X}");
        }
    }
    out
}

/// The YAML of a value as `yaml.dump(value, Dumper=_IndentedDumper,
/// sort_keys=False)` writes it, see the module.
pub fn dump(value: &Value) -> String {
    let mut emitter = Emitter::new();
    emitter.node(
        &represent(value),
        Context {
            root: true,
            ..Context::default()
        },
    );
    // the end of the document and of the stream
    emitter.write_indent();
    if emitter.open_ended {
        emitter.write_indicator("...", true, false, false);
        emitter.write_indent();
    }
    emitter.out
}
