//! C analysis behind the QNX message-passing idioms of `event_sensor`.
//!
//! The idioms in `frameworks.yaml` find the call sites. This module answers
//! what a regex cannot: which connection a `MsgSend` uses, and which type its
//! buffer has. It never guesses. A handle is known when a connect call in the
//! same function set it, or when it is a file-scope variable that only connect
//! calls set. A buffer passed on as `void *` is followed one call back, within
//! the file. Anything else is unknown.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use tree_sitter::{Node, Parser, Tree};

/// One `MsgSend*` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendCall {
    pub line: u32,
    /// Lines of the connect calls whose result this call sends on. A handle
    /// kept at file scope can have more than one.
    pub connect_lines: Vec<u32>,
    /// Declared type of the send buffer, without `struct`.
    pub payload_type: Option<String>,
}

pub fn parse(content: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&tree_sitter_c::LANGUAGE.into()).ok()?;
    parser.parse(content, None)
}

/// A C file, parsed once for every question asked about it.
pub struct CFile<'a> {
    text: Cow<'a, str>,
    tree: Option<Tree>,
}

impl<'a> CFile<'a> {
    /// `content` with comments blanked out. Line numbers and columns are kept.
    pub fn new(content: &'a str) -> Self {
        let mut comments = Vec::new();
        let tree = parse(content);
        if let Some(tree) = &tree {
            visit(tree.root_node(), &mut |node| {
                if node.kind() == "comment" {
                    comments.push(node.byte_range());
                }
            });
        }
        if comments.is_empty() {
            let text = Cow::Borrowed(content);
            return Self { text, tree };
        }
        drop(tree);
        let mut bytes = content.as_bytes().to_vec();
        for byte in comments.into_iter().flat_map(|range| range) {
            if bytes[byte] != b'\n' {
                bytes[byte] = b' ';
            }
        }
        let text = String::from_utf8(bytes).map_or(Cow::Borrowed(content), Cow::Owned);
        let tree = parse(&text);
        Self { text, tree }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Every call `is_send` accepts by name. `is_connect` says whether the call
    /// that starts on a line opens a connection.
    pub fn send_calls(
        &self,
        is_send: &dyn Fn(&str) -> bool,
        is_connect: &dyn Fn(u32) -> bool,
    ) -> Vec<SendCall> {
        let Some(tree) = &self.tree else {
            return Vec::new();
        };
        let source = self.text.as_bytes();
        let mut functions = Vec::new();
        visit(tree.root_node(), &mut |node| {
            if node.kind() == "function_definition" {
                functions.push(node);
            }
        });
        let shared = file_scope_handles(tree.root_node(), &functions, source, is_connect);
        let mut out = Vec::new();
        let mut senders: Vec<Sender> = Vec::new();
        for function in &functions {
            let file = File {
                source,
                is_connect,
                shared: &shared,
            };
            function_sends(*function, &file, &mut |name, call| {
                if !is_send(name) {
                    return;
                }
                let buffer = has_plain_buffer(name)
                    .then(|| call.arguments.get(1))
                    .flatten();
                out.push(SendCall {
                    line: call.line,
                    connect_lines: call.handle_of(0),
                    payload_type: buffer.and_then(|buffer| call.type_of(*buffer)),
                });
                let passed_on = buffer.and_then(|buffer| call.untyped_parameter(*buffer));
                if let (Some(index), Some(name)) = (passed_on, function_name(*function, source)) {
                    senders.push(Sender {
                        name,
                        index,
                        connect_lines: call.handle_of(0),
                    });
                }
            });
        }
        senders.retain(|sender| !sender.connect_lines.is_empty());
        for function in functions.iter().filter(|_| !senders.is_empty()) {
            let file = File {
                source,
                is_connect,
                shared: &shared,
            };
            function_sends(*function, &file, &mut |name, call| {
                let Some(sender) = senders.iter().find(|sender| sender.name == name) else {
                    return;
                };
                let payload_type = call
                    .arguments
                    .get(sender.index)
                    .and_then(|buffer| call.type_of(*buffer));
                if payload_type.is_some() {
                    out.push(SendCall {
                        line: call.line,
                        connect_lines: sender.connect_lines.clone(),
                        payload_type,
                    });
                }
            });
        }
        out
    }

    /// The names that a function sets, or takes the address of, without declaring
    /// them.
    pub fn assigned_at_file_scope(&self) -> BTreeSet<String> {
        let mut assigned = BTreeSet::new();
        let Some(tree) = &self.tree else {
            return assigned;
        };
        let source = self.text.as_bytes();
        visit(tree.root_node(), &mut |node| {
            if node.kind() != "function_definition" {
                return;
            }
            let locals = local_names(node, source);
            visit(node, &mut |node| {
                let target = match node.kind() {
                    "assignment_expression" => node.child_by_field_name("left"),
                    "pointer_expression" if text(node, source).starts_with('&') => {
                        node.child_by_field_name("argument")
                    }
                    _ => None,
                };
                if let Some(target) = target.filter(|target| target.kind() == "identifier") {
                    let name = text(target, source);
                    if !locals.contains(name) {
                        assigned.insert(name.to_owned());
                    }
                }
            });
        });
        assigned
    }

    /// The string that the variable `name` starts with in the function around
    /// `line`, and whether that function can set it to something else.
    pub fn local_string(&self, name: &str, line: u32) -> Option<(String, bool)> {
        let tree = self.tree.as_ref()?;
        let source = self.text.as_bytes();
        let mut function = None;
        visit(tree.root_node(), &mut |node| {
            let last = node.end_position().row as u32 + 1;
            if node.kind() == "function_definition" && (line_of(node)..=last).contains(&line) {
                function = Some(node);
            }
        });
        let mut values = Vec::new();
        let mut declarations = 0;
        let mut can_change = false;
        visit(function?, &mut |node| {
            let is_name = |node: Option<Node<'_>>| {
                node.is_some_and(|n| n.kind() == "identifier" && text(n, source) == name)
            };
            match node.kind() {
                "declaration" | "parameter_declaration" => {
                    let mut cursor = node.walk();
                    for declarator in node.children_by_field_name("declarator", &mut cursor) {
                        if declared_name(declarator, source).as_deref() == Some(name) {
                            declarations += 1;
                            let value = declarator.child_by_field_name("value");
                            values.extend(value.and_then(|value| plain_string(value, source)));
                        }
                    }
                }
                "assignment_expression" => {
                    can_change |= is_name(node.child_by_field_name("left"));
                }
                "pointer_expression" if text(node, source).starts_with('&') => {
                    can_change |= is_name(node.child_by_field_name("argument"));
                }
                _ => {}
            }
        });
        match (declarations, values.pop()) {
            (1, Some(value)) => Some((value, can_change)),
            _ => None,
        }
    }
}

/// The source from the start of line `index` to the end of the calls opened on
/// it, so a pattern can match a call whose arguments span lines.
pub fn call_text(lines: &[&str], index: usize) -> String {
    const MAX_LINES: usize = 32;
    let mut text = String::new();
    let mut depth = 0i32;
    for line in lines.iter().skip(index).take(MAX_LINES) {
        let (mut quote, mut escaped) = (None, false);
        for c in line.chars() {
            match quote {
                Some(_) if escaped => escaped = false,
                Some(_) if c == '\\' => escaped = true,
                Some(q) if c == q => quote = None,
                Some(_) => {}
                None if c == '"' || c == '\'' => quote = Some(c),
                None if c == '(' => depth += 1,
                None if c == ')' => depth -= 1,
                None => {}
            }
        }
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(line);
        if depth <= 0 {
            break;
        }
    }
    text
}

/// `text` up to the end of the first call in it.
pub fn first_call(text: &str) -> &str {
    let (mut depth, mut quote, mut escaped) = (0i32, None, false);
    for (at, c) in text.char_indices() {
        match quote {
            Some(_) if escaped => escaped = false,
            Some(_) if c == '\\' => escaped = true,
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c == '(' => depth += 1,
            None if c == ')' => {
                depth -= 1;
                if depth <= 0 {
                    return &text[..=at];
                }
            }
            None => {}
        }
    }
    text
}

/// The headers a file includes, as written between the quotes or brackets.
pub fn includes(content: &str) -> Vec<String> {
    include_lines(content).map(|(_, name)| name).collect()
}

/// The headers a file includes with quotes.
pub fn quoted_includes(content: &str) -> impl Iterator<Item = String> + '_ {
    include_lines(content).filter_map(|(quoted, name)| quoted.then_some(name))
}

fn include_lines(content: &str) -> impl Iterator<Item = (bool, String)> + '_ {
    content.lines().filter_map(|line| {
        let rest = line.trim_start().strip_prefix('#')?.trim_start();
        let rest = rest.strip_prefix("include")?.trim_start();
        let (quoted, close) = match rest.chars().next()? {
            '"' => (true, '"'),
            '<' => (false, '>'),
            _ => return None,
        };
        let rest = &rest[1..];
        Some((quoted, rest[..rest.find(close)?].to_owned()))
    })
}

/// Whether `#include "<include>"` can mean the file at `path`, whose
/// repository contributes some prefix of it as an include directory.
pub fn names_header(include: &str, path: &str) -> bool {
    let include = include.trim_start_matches("./").trim_start_matches("../");
    let include = include.rsplit("../").next().unwrap_or(include);
    !include.is_empty()
        && path
            .strip_suffix(include)
            .is_some_and(|prefix| prefix.is_empty() || prefix.ends_with('/'))
}

/// A function that sends a `void *` parameter: its callers know the type.
struct Sender {
    name: String,
    /// Position of the buffer among the parameters.
    index: usize,
    connect_lines: Vec<u32>,
}

struct File<'f> {
    source: &'f [u8],
    is_connect: &'f dyn Fn(u32) -> bool,
    /// File-scope handles, with the lines that connect them.
    shared: &'f BTreeMap<String, Vec<u32>>,
}

/// A call, with what its function has established up to it.
struct CallSite<'c, 't> {
    line: u32,
    arguments: Vec<Node<'t>>,
    source: &'c [u8],
    shared: &'c BTreeMap<String, Vec<u32>>,
    handles: &'c Handles,
    types: &'c BTreeMap<String, String>,
    locals: &'c BTreeSet<String>,
    parameters: &'c [Option<String>],
}

/// The connections each variable may hold, in source order.
type Handles = BTreeMap<String, Vec<Connect>>;

struct Connect {
    line: u32,
    /// The branch the call is in, and the statement that branch belongs to.
    branch: Option<(Range<usize>, Range<usize>)>,
}

/// The lines of the connections that can reach `position`: back to the last one
/// that every way there passes through.
fn reaching(connects: &[Connect], position: usize) -> Vec<u32> {
    let mut lines = Vec::new();
    for connect in connects.iter().rev() {
        let certain = match &connect.branch {
            None => true,
            Some((branch, _)) if branch.contains(&position) => true,
            // The other branch of the same statement.
            Some((_, statement)) if statement.contains(&position) => continue,
            Some(_) => false,
        };
        lines.push(connect.line);
        if certain {
            break;
        }
    }
    lines.reverse();
    lines
}

/// The innermost part of a function around `node` that may not run.
fn branch_of(node: Node<'_>) -> Option<(Range<usize>, Range<usize>)> {
    let mut inner = node;
    while let Some(outer) = inner.parent() {
        let is_branch = match outer.kind() {
            "if_statement" => ["consequence", "alternative"]
                .iter()
                .any(|field| outer.child_by_field_name(field) == Some(inner)),
            "while_statement" | "for_statement" => outer.child_by_field_name("body") == Some(inner),
            "function_definition" => return None,
            _ => inner.kind() == "case_statement",
        };
        if is_branch {
            return Some((inner.byte_range(), outer.byte_range()));
        }
        inner = outer;
    }
    None
}

impl CallSite<'_, '_> {
    fn handle_of(&self, index: usize) -> Vec<u32> {
        let Some(handle) = self
            .arguments
            .get(index)
            .filter(|a| a.kind() == "identifier")
        else {
            return Vec::new();
        };
        let name = text(*handle, self.source);
        match self.handles.get(name) {
            Some(connects) => reaching(connects, handle.start_byte()),
            None if self.locals.contains(name) => Vec::new(),
            None => self.shared.get(name).cloned().unwrap_or_default(),
        }
    }

    fn type_of(&self, buffer: Node<'_>) -> Option<String> {
        self.types.get(buffer_name(buffer, self.source)?).cloned()
    }

    /// The parameter `buffer` is, when its declaration does not name a type.
    fn untyped_parameter(&self, buffer: Node<'_>) -> Option<usize> {
        let name = buffer_name(buffer, self.source)?;
        if self.types.contains_key(name) {
            return None;
        }
        self.parameters
            .iter()
            .position(|parameter| parameter.as_deref() == Some(name))
    }
}

fn function_name(function: Node<'_>, source: &[u8]) -> Option<String> {
    declared_name(function.child_by_field_name("declarator")?, source)
}

fn parameter_names(function: Node<'_>, source: &[u8]) -> Vec<Option<String>> {
    let mut declarator = function.child_by_field_name("declarator");
    while let Some(node) = declarator {
        if let Some(list) = node.child_by_field_name("parameters") {
            let mut cursor = list.walk();
            return list
                .named_children(&mut cursor)
                .filter(|node| node.kind() == "parameter_declaration")
                .map(|node| declared_name(node.child_by_field_name("declarator")?, source))
                .collect();
        }
        declarator = node.child_by_field_name("declarator");
    }
    Vec::new()
}

/// Every name a function declares, parameters included.
fn local_names(function: Node<'_>, source: &[u8]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    visit(function, &mut |node| {
        if matches!(node.kind(), "declaration" | "parameter_declaration") {
            let mut cursor = node.walk();
            names.extend(
                node.children_by_field_name("declarator", &mut cursor)
                    .filter_map(|declarator| declared_name(declarator, source)),
            );
        }
    });
    names
}

/// The variables declared at file scope that hold a connection, with the lines
/// of the calls that open it. One that anything else can set is left out.
fn file_scope_handles(
    root: Node<'_>,
    functions: &[Node<'_>],
    source: &[u8],
    is_connect: &dyn Fn(u32) -> bool,
) -> BTreeMap<String, Vec<u32>> {
    let mut handles: BTreeMap<String, Vec<u32>> = BTreeMap::new();
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        if node.kind() == "function_definition" {
            continue;
        }
        if node.kind() == "declaration" {
            if !text(node, source).starts_with("extern") {
                let mut cursor = node.walk();
                for declarator in node.children_by_field_name("declarator", &mut cursor) {
                    if let Some(name) = declared_name(declarator, source) {
                        handles.insert(name, Vec::new());
                    }
                }
            }
            continue;
        }
        let mut cursor = node.walk();
        stack.extend(node.named_children(&mut cursor));
    }
    let mut unknown: BTreeSet<String> = BTreeSet::new();
    for function in functions {
        let locals = local_names(*function, source);
        visit(*function, &mut |node| {
            let (target, value) = match node.kind() {
                "assignment_expression" => (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ),
                "pointer_expression" if text(node, source).starts_with('&') => {
                    (node.child_by_field_name("argument"), None)
                }
                _ => return,
            };
            let Some(name) = target
                .filter(|target| target.kind() == "identifier")
                .map(|target| text(target, source))
                .filter(|name| !locals.contains(*name))
            else {
                return;
            };
            let Some(lines) = handles.get_mut(name) else {
                return;
            };
            match value.map(unwrap_expression) {
                Some(call) if call.kind() == "call_expression" && is_connect(line_of(call)) => {
                    lines.push(line_of(call));
                }
                // `fd = -1` marks it closed.
                Some(value) if is_constant(value) => {}
                _ => {
                    unknown.insert(name.to_owned());
                }
            }
        });
    }
    handles.retain(|name, lines| !lines.is_empty() && !unknown.contains(name));
    handles
}

fn is_constant(value: Node<'_>) -> bool {
    match value.kind() {
        "number_literal" | "null" => true,
        "unary_expression" => value
            .child_by_field_name("argument")
            .is_some_and(is_constant),
        _ => false,
    }
}

fn plain_string(node: Node<'_>, source: &[u8]) -> Option<String> {
    let spelled = text(unwrap_expression(node), source);
    let inner = spelled.strip_prefix('"')?.strip_suffix('"')?;
    (!inner.is_empty() && !inner.contains(['"', '\\'])).then(|| inner.to_owned())
}

/// Walk one function and report every call by name.
fn function_sends<'t>(
    function: Node<'t>,
    file: &File<'_>,
    on_call: &mut dyn FnMut(&str, &CallSite<'_, 't>),
) {
    let (source, is_connect) = (file.source, file.is_connect);
    let locals = local_names(function, source);
    let parameters = parameter_names(function, source);
    // Both maps follow source order, so a reassigned handle or a shadowed
    // buffer takes the meaning it has at the call.
    let mut handles: Handles = BTreeMap::new();
    let mut types: BTreeMap<String, String> = BTreeMap::new();
    visit(function, &mut |node| match node.kind() {
        "declaration" | "parameter_declaration" => {
            let Some(ty) = node.child_by_field_name("type") else {
                return;
            };
            let ty = type_name(ty, source);
            let mut cursor = node.walk();
            for declarator in node.children_by_field_name("declarator", &mut cursor) {
                let Some(name) = declared_name(declarator, source) else {
                    continue;
                };
                handles.remove(&name);
                match &ty {
                    Some(ty) => types.insert(name, ty.clone()),
                    None => types.remove(&name),
                };
            }
        }
        "init_declarator" => {
            let target = node
                .child_by_field_name("declarator")
                .and_then(|d| declared_name(d, source));
            bind_handle(
                node.child_by_field_name("value"),
                target,
                is_connect,
                &mut handles,
            );
        }
        "assignment_expression" => {
            let target = node
                .child_by_field_name("left")
                .filter(|left| left.kind() == "identifier")
                .map(|left| text(left, source).to_owned());
            bind_handle(
                node.child_by_field_name("right"),
                target,
                is_connect,
                &mut handles,
            );
        }
        "call_expression" => {
            let Some(name) = node.child_by_field_name("function") else {
                return;
            };
            if name.kind() != "identifier" {
                return;
            }
            let site = CallSite {
                line: line_of(node),
                arguments: call_arguments(node),
                source,
                shared: file.shared,
                handles: &handles,
                types: &types,
                locals: &locals,
                parameters: &parameters,
            };
            on_call(text(name, source), &site);
        }
        _ => {}
    });
}

/// Whether argument 2 is the message itself. The `v` variants take an `iov_t`
/// list there, and a pulse carries a code and a value.
fn has_plain_buffer(call: &str) -> bool {
    let call = call.strip_suffix("_r").unwrap_or(call);
    matches!(
        call.strip_suffix("nc").unwrap_or(call),
        "MsgSend" | "MsgSendsv"
    )
}

fn bind_handle(
    value: Option<Node<'_>>,
    target: Option<String>,
    is_connect: &dyn Fn(u32) -> bool,
    handles: &mut Handles,
) {
    let Some(target) = target else { return };
    match value.map(unwrap_expression) {
        Some(call) if call.kind() == "call_expression" && is_connect(line_of(call)) => {
            let branch = branch_of(call);
            let connects = handles.entry(target).or_default();
            match &branch {
                None => connects.clear(),
                // What the same branch did before is replaced.
                Some((now, _)) => connects.retain(|connect| {
                    connect
                        .branch
                        .as_ref()
                        .is_none_or(|(earlier, _)| !now.contains(&earlier.start))
                }),
            }
            connects.push(Connect {
                line: line_of(call),
                branch,
            });
        }
        _ => {
            handles.remove(&target);
        }
    }
}

/// `&msg`, `msg`, `(void *)&msg` and `&msgs[0]` all send `msg`. A member such
/// as `ctx->msg` has a type this function does not show.
fn buffer_name<'a>(node: Node<'_>, source: &'a [u8]) -> Option<&'a str> {
    let node = unwrap_expression(node);
    match node.kind() {
        "identifier" => Some(text(node, source)),
        "pointer_expression" | "subscript_expression" => {
            buffer_name(node.child_by_field_name("argument")?, source)
        }
        _ => None,
    }
}

fn unwrap_expression(node: Node<'_>) -> Node<'_> {
    let inner = match node.kind() {
        "parenthesized_expression" => node.named_child(0),
        "cast_expression" => node.child_by_field_name("value"),
        _ => None,
    };
    inner.map_or(node, unwrap_expression)
}

fn call_arguments(call: Node<'_>) -> Vec<Node<'_>> {
    let Some(list) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut cursor = list.walk();
    list.named_children(&mut cursor)
        .filter(|node| node.kind() != "comment")
        .collect()
}

fn type_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "type_identifier" => Some(text(node, source).to_owned()),
        "struct_specifier" | "union_specifier" => node
            .child_by_field_name("name")
            .map(|name| text(name, source).to_owned()),
        _ => None,
    }
}

/// The identifier a declarator declares, under any `*`, `[]` and `= value`.
pub fn declared_name(node: Node<'_>, source: &[u8]) -> Option<String> {
    match node.kind() {
        "identifier" | "field_identifier" | "type_identifier" => {
            Some(text(node, source).to_owned())
        }
        "parenthesized_declarator" | "attributed_declarator" => {
            declared_name(node.named_child(0)?, source)
        }
        _ => declared_name(node.child_by_field_name("declarator")?, source),
    }
}

pub fn text<'a>(node: Node<'_>, source: &'a [u8]) -> &'a str {
    std::str::from_utf8(&source[node.byte_range()]).unwrap_or("")
}

fn line_of(node: Node<'_>) -> u32 {
    node.start_position().row as u32 + 1
}

/// Depth-first, in source order, without recursion: generated C nests deeply.
pub fn visit<'t>(root: Node<'t>, f: &mut dyn FnMut(Node<'t>)) {
    let mut stack = vec![root];
    while let Some(node) = stack.pop() {
        f(node);
        let first = stack.len();
        stack.extend(node.children(&mut node.walk()));
        stack[first..].reverse();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sends(body: &str) -> Vec<SendCall> {
        let connects: Vec<u32> = (1u32..)
            .zip(body.lines())
            .filter(|(_, line)| line.contains("name_open("))
            .map(|(number, _)| number)
            .collect();
        CFile::new(body).send_calls(&|name| name.starts_with("MsgSend"), &|line| {
            connects.contains(&line)
        })
    }

    fn send(line: u32, connect_line: Option<u32>, payload: Option<&str>) -> SendCall {
        SendCall {
            line,
            connect_lines: connect_line.into_iter().collect(),
            payload_type: payload.map(str::to_owned),
        }
    }

    #[test]
    fn a_send_is_tied_to_the_connection_made_in_the_same_function() {
        assert_eq!(
            sends("void a(void) {\n int c;\n msg_t m;\n if ((c = name_open(\"x\", 0)) == -1) return;\n MsgSend(c,\n  &m, 1, 0, 0);\n}\nvoid b(int c) {\n MsgSend(c, 0, 0, 0, 0);\n}\n"),
            [send(5, Some(4), Some("msg_t")), send(9, None, None)]
        );
    }

    #[test]
    fn a_reassigned_handle_is_no_longer_that_connection() {
        assert_eq!(
            sends("void a(void) {\n int c = name_open(\"x\", 0);\n c = other();\n MsgSend(c, 0, 0, 0, 0);\n}\n"),
            [send(4, None, None)]
        );
    }

    #[test]
    fn a_handle_opened_in_one_branch_may_still_be_the_other_connection() {
        let lines = |body: &str| -> Vec<Vec<u32>> {
            sends(&format!("void a(int x) {{\n int c;\n{body}\n}}\n"))
                .into_iter()
                .map(|send| send.connect_lines)
                .collect()
        };
        assert_eq!(
            lines("if (x)\n c = name_open(\"a\", 0);\n else\n c = name_open(\"b\", 0);\n MsgSend(c, 0, 0, 0, 0);"),
            [[4, 6]]
        );
        assert_eq!(
            lines("if (x) {\n c = name_open(\"a\", 0);\n MsgSend(c, 0, 0, 0, 0);\n } else {\n c = name_open(\"b\", 0);\n MsgSend(c, 0, 0, 0, 0);\n }"),
            [[4], [7]],
            "inside a branch the connection is the one made there"
        );
        assert_eq!(
            lines("c = name_open(\"a\", 0);\n MsgSend(c, 0, 0, 0, 0);\n c = name_open(\"b\", 0);\n MsgSend(c, 0, 0, 0, 0);"),
            [[3], [5]],
            "a second connection in sequence replaces the first"
        );
        assert_eq!(
            lines("if ((c = name_open(\"a\", 0)) == -1)\n return;\n MsgSend(c, 0, 0, 0, 0);"),
            [[3]]
        );
    }

    #[test]
    fn a_file_scope_handle_is_known_when_only_connects_set_it() {
        let file = |other: &str| {
            sends(&format!(
                "static int fd = -1;\nvoid o(void) {{\n fd = name_open(\"x\", 0);\n}}\nvoid s(void) {{\n msg_t m;\n MsgSend(fd, &m, 1, 0, 0);\n}}\n{other}\n"
            ))
        };
        let known = [send(7, Some(3), Some("msg_t"))];
        let unknown = [send(7, None, Some("msg_t"))];
        assert_eq!(file(""), known);
        assert_eq!(file("void c(void) { fd = -1; }"), known);
        assert_eq!(file("void c(void) { int fd = other(); }"), known);
        assert_eq!(file("void c(void) { fd = other(); }"), unknown);
        assert_eq!(file("void c(void) { other(&fd); }"), unknown);
        assert_eq!(
            sends("int fd;\nvoid o(void) {\n fd = name_open(\"x\", 0);\n}\nvoid s(int fd) {\n MsgSend(fd, 0, 0, 0, 0);\n}\n"),
            [send(6, None, None)],
            "a parameter of the same name is another handle"
        );
    }

    #[test]
    fn a_void_buffer_gets_its_type_from_the_callers() {
        assert_eq!(
            sends("int fd;\nvoid o(void) {\n fd = name_open(\"x\", 0);\n}\nint put(size_t n, void *b) {\n return MsgSend(fd, b, n, 0, 0);\n}\nvoid a(void) {\n msg_t m;\n put(1, &m);\n put(1, unknown);\n}\n"),
            [send(6, Some(3), None), send(10, Some(3), Some("msg_t"))]
        );
        assert_eq!(
            sends("int put(int c, void *b) {\n return MsgSend(c, b, 1, 0, 0);\n}\nvoid a(void) {\n msg_t m;\n put(1, &m);\n}\n"),
            [send(2, None, None)],
            "the connection is unknown, so the callers say nothing"
        );
    }

    #[test]
    fn a_local_string_says_whether_it_can_change() {
        let read = |body: &str| {
            let source = format!("void f(char *o) {{\n{body}\n use(p);\n}}\n");
            CFile::new(&source).local_string("p", 3)
        };
        assert_eq!(
            read("const char *p = \"/dev/a\";"),
            Some(("/dev/a".into(), false))
        );
        assert_eq!(
            read("const char *p = \"/dev/a\"; if (o) p = o;"),
            Some(("/dev/a".into(), true))
        );
        assert_eq!(
            read("char *p = \"/dev/a\"; change(&p);"),
            Some(("/dev/a".into(), true))
        );
        assert_eq!(read("const char *p = o;"), None);
        assert_eq!(
            read("const char *p = \"a\"; { const char *p = \"b\"; }"),
            None
        );
    }

    #[test]
    fn the_buffer_type_is_read_through_casts_and_struct_tags() {
        assert_eq!(
            sends("void a(int c, struct req *r) {\n msg_t m[2];\n MsgSend(c, (const void *)&m[0], 1, 0, 0);\n MsgSend(c, r, 1, 0, 0);\n MsgSend(c, &ctx->m, 1, 0, 0);\n MsgSendv(c, m, 1, 0, 0);\n MsgSendPulse(c, 1, 2, 3);\n}\n")
                .into_iter()
                .map(|s| s.payload_type)
                .collect::<Vec<_>>(),
            [Some("msg_t".into()), Some("req".into()), None, None, None]
        );
    }

    #[test]
    fn comments_are_blanked_without_moving_anything() {
        let source = "a(); /* name_open(\"x\")\n b */ c(\"/* kept */\"); // d\n";
        let file = CFile::new(source);
        let blank = file.text();
        assert_eq!(blank.len(), source.len());
        assert!(!blank.contains("name_open") && !blank.contains(" b "));
        assert_eq!(blank.lines().nth(1).unwrap().trim(), "c(\"/* kept */\");");
    }

    #[test]
    fn call_text_stops_where_the_call_closes() {
        let lines = ["f(a,", "  \")\", b);", "g();"];
        assert_eq!(call_text(&lines, 0), "f(a,\n  \")\", b);");
        assert_eq!(call_text(&lines, 2), "g();");
    }

    #[test]
    fn includes_are_read_in_both_spellings() {
        assert_eq!(
            includes("#include <sys/a.h>\n # include \"../b.h\"\n#define include\n"),
            ["sys/a.h", "../b.h"]
        );
        assert_eq!(
            quoted_includes("#include <sys/a.h>\n#include \"b.h\"\n").collect::<Vec<_>>(),
            ["b.h"]
        );
    }

    #[test]
    fn an_include_names_a_file_by_whole_path_segments() {
        assert!(names_header("sensor_msg.h", "include/sensor_msg.h"));
        assert!(names_header(
            "../include/sensor_msg.h",
            "include/sensor_msg.h"
        ));
        assert!(names_header("acme/msg.h", "public/acme/msg.h"));
        assert!(!names_header("msg.h", "include/sensor_msg.h"));
        assert!(!names_header("other/msg.h", "acme/msg.h"));
        assert!(!names_header("", "msg.h"));
    }
}
