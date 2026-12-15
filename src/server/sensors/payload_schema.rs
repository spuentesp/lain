//! Payload schema parser for event topics and RPC messages.
//!
//! Parses:
//! - Avro schemas (`.avsc`, Avro JSON)
//! - JSON Schemas (`.json`, `.schema.json`)
//! - Protobuf messages (`.proto`)
//! - C structs in headers (`.h`)
//!
//! Emits [`ParsedPayloadSchema`] records containing flattened [`ParsedField`]s
//! with JSON paths and [`FieldMeta`] type descriptors.

use crate::federation::contracts::model::{
    FieldMeta, JsonPath, PathSegment, QnxStructFact, QnxStructField, TypeDesc,
};
use crate::server::sensors::util_tokenize::{
    find_matching_close, join_continued_lines, starts_with_keyword, strip_comments, CommentSyntax,
};
use std::collections::{BTreeMap, BTreeSet};

/// A parsed payload schema extracted from a schema file.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedPayloadSchema {
    pub name: String,
    pub topic: Option<String>,
    pub fields: Vec<ParsedField>,
    /// The C layout, for a struct parsed from a header.
    pub c_layout: Option<QnxStructFact>,
}

/// Parse the C struct definitions of a header into payload schemas, in
/// declaration order. A field whose type is another struct of the same header
/// is replaced by that struct's fields, as the compiler lays them out.
pub fn parse_c_structs(content: &str) -> Vec<ParsedPayloadSchema> {
    use crate::server::sensors::qnx_c::{parse, visit};

    let Some(tree) = parse(content) else {
        return Vec::new();
    };
    let source = content.as_bytes();
    let mut structs: Vec<CStruct> = Vec::new();
    visit(tree.root_node(), &mut |node| {
        if matches!(node.kind(), "struct_specifier" | "union_specifier") {
            structs.extend(CStruct::read(node, source));
        }
    });
    let names = CNames::read(tree.root_node(), source);
    for item in &mut structs {
        for tag in item.names.clone() {
            for alias in names.tag_typedefs.get(&tag).into_iter().flatten() {
                if !item.names.contains(alias) {
                    item.names.push(alias.clone());
                }
            }
        }
        for field in &mut item.fields {
            field.c_type = names.resolve(&field.c_type);
        }
    }
    structs
        .iter()
        .map(|item| {
            let mut fields = Vec::new();
            let conditional = item.flatten(&structs, "", &mut Vec::new(), &mut fields);
            ParsedPayloadSchema {
                name: item.names[0].clone(),
                topic: None,
                fields: fields
                    .iter()
                    .map(|field| ParsedField {
                        path: c_json_path(&field.path),
                        meta: FieldMeta {
                            ty: c_type_desc(&field.c_type),
                            required: true,
                            nullable: false,
                            enum_values: None,
                        },
                        line: field.line,
                    })
                    .collect(),
                c_layout: Some(QnxStructFact {
                    aliases: item.names[1..].to_vec(),
                    conditional,
                    fields: fields
                        .into_iter()
                        .map(|field| QnxStructField {
                            path: field.path,
                            c_type: field.c_type,
                        })
                        .collect(),
                }),
            }
        })
        .collect()
}

/// What a header's macros and typedefs stand for, when there is one answer.
#[derive(Default)]
struct CNames {
    /// `#define LEN 16`. `None` after a second, different value.
    sizes: BTreeMap<String, Option<String>>,
    /// `typedef uint16_t reading_t;`, with the same rule.
    scalars: BTreeMap<String, Option<String>>,
    /// `typedef struct req req_t;`, by tag.
    tag_typedefs: BTreeMap<String, Vec<String>>,
}

impl CNames {
    fn read(root: tree_sitter::Node<'_>, source: &[u8]) -> Self {
        use crate::server::sensors::qnx_c::{text, visit};

        fn record(names: &mut BTreeMap<String, Option<String>>, name: &str, value: &str) {
            names
                .entry(name.to_owned())
                .and_modify(|known| {
                    if known.as_deref() != Some(value) {
                        *known = None;
                    }
                })
                .or_insert_with(|| Some(value.to_owned()));
        }

        let mut out = Self::default();
        visit(root, &mut |node| match node.kind() {
            "preproc_def" => {
                let name = node.child_by_field_name("name");
                let value = node.child_by_field_name("value");
                if let (Some(name), Some(value)) = (name, value) {
                    record(
                        &mut out.sizes,
                        text(name, source),
                        text(value, source).trim(),
                    );
                }
            }
            "type_definition" => {
                let Some(ty) = node.child_by_field_name("type") else {
                    return;
                };
                let mut cursor = node.walk();
                let names = node
                    .children_by_field_name("declarator", &mut cursor)
                    .filter(|declarator| declarator.kind() == "type_identifier")
                    .map(|declarator| text(declarator, source));
                let is_scalar = matches!(
                    ty.kind(),
                    "primitive_type" | "sized_type_specifier" | "type_identifier"
                );
                let tag = ty
                    .child_by_field_name("name")
                    .filter(|_| ty.child_by_field_name("body").is_none())
                    .filter(|_| matches!(ty.kind(), "struct_specifier" | "union_specifier"));
                for name in names {
                    if is_scalar {
                        record(&mut out.scalars, name, &squeeze(text(ty, source)));
                    } else if let Some(tag) = tag {
                        out.tag_typedefs
                            .entry(text(tag, source).to_owned())
                            .or_default()
                            .push(name.to_owned());
                    }
                }
            }
            _ => {}
        });
        out
    }

    /// `c_type` with its typedef and array sizes replaced by what they mean.
    fn resolve(&self, c_type: &str) -> String {
        let (base, shape) = split_shape(c_type);
        let mut base = base;
        for _ in 0..8 {
            match self.scalars.get(base) {
                Some(Some(next)) => base = next,
                _ => break,
            }
        }
        let mut out = base.to_owned();
        let mut rest = shape;
        while let Some((before, after)) = rest.split_once('[') {
            let Some((size, tail)) = after.split_once(']') else {
                break;
            };
            let value = match self.sizes.get(size) {
                Some(Some(value)) if value.starts_with(|c: char| c.is_ascii_digit()) => value,
                _ => size,
            };
            out.push_str(&format!("{before}[{value}]"));
            rest = tail;
        }
        out.push_str(rest);
        out
    }
}

/// `char[16]` is `char` and `[16]`.
fn split_shape(c_type: &str) -> (&str, &str) {
    c_type.split_at(c_type.find(['[', '*', ':']).unwrap_or(c_type.len()))
}

/// One struct as written. `names[0]` is the name a schema gets: the typedef
/// name when there is one, else the tag.
struct CStruct {
    names: Vec<String>,
    fields: Vec<CField>,
    conditional: bool,
}

#[derive(Clone)]
struct CField {
    path: String,
    /// The type as spelled, with pointers, array sizes and bit widths.
    c_type: String,
    line: u32,
}

/// How many members one struct may expand to. Beyond it, an embedded struct
/// stays one field with its type name.
const MAX_EXPANSION: usize = 10_000;

impl CStruct {
    fn read(node: tree_sitter::Node<'_>, source: &[u8]) -> Option<Self> {
        use crate::server::sensors::qnx_c::{declared_name, text};

        let body = node.child_by_field_name("body")?;
        let mut names = Vec::new();
        if let Some(typedef) = node.parent().filter(|p| p.kind() == "type_definition") {
            let mut cursor = typedef.walk();
            names.extend(
                typedef
                    .children_by_field_name("declarator", &mut cursor)
                    // `typedef struct {..} *p;` names a pointer, not the struct.
                    .filter(|d| d.kind() == "type_identifier")
                    .filter_map(|d| declared_name(d, source)),
            );
        }
        names.extend(
            node.child_by_field_name("name")
                .map(|name| text(name, source).to_owned()),
        );
        if names.is_empty() {
            return None;
        }
        let mut out = Self {
            names,
            fields: Vec::new(),
            conditional: false,
        };
        out.read_body(body, source, "");
        Some(out)
    }

    fn read_body(&mut self, body: tree_sitter::Node<'_>, source: &[u8], prefix: &str) {
        use crate::server::sensors::qnx_c::{declared_name, text};

        let mut cursor = body.walk();
        for node in body.named_children(&mut cursor) {
            if node.kind().starts_with("preproc_") {
                // Every branch's members are candidates. The flag says the
                // list is not one definite layout.
                if matches!(
                    node.kind(),
                    "preproc_if"
                        | "preproc_ifdef"
                        | "preproc_else"
                        | "preproc_elif"
                        | "preproc_elifdef"
                ) {
                    self.conditional = true;
                    self.read_body(node, source, prefix);
                }
                continue;
            }
            if node.kind() != "field_declaration" {
                continue;
            }
            let Some(ty) = node.child_by_field_name("type") else {
                continue;
            };
            let nested = ty
                .child_by_field_name("body")
                .filter(|_| matches!(ty.kind(), "struct_specifier" | "union_specifier"));
            let mut inner = node.walk();
            let declarators: Vec<_> = node
                .children_by_field_name("declarator", &mut inner)
                .collect();
            if declarators.is_empty() {
                // An anonymous member: its fields belong to the parent.
                if let Some(nested) = nested {
                    self.read_body(nested, source, prefix);
                }
                continue;
            }
            for declarator in declarators {
                let Some(name) = declared_name(declarator, source) else {
                    continue;
                };
                let shape = squeeze(&text(declarator, source).replacen(&name, "", 1));
                let path = format!("{prefix}{name}");
                if let Some(nested) = nested.filter(|_| !shape.contains('*')) {
                    self.read_body(nested, source, &format!("{path}{shape}."));
                    continue;
                }
                let width = declarator
                    .next_sibling()
                    .filter(|next| next.kind() == "bitfield_clause")
                    .map(|width| squeeze(text(width, source)))
                    .unwrap_or_default();
                let mut base = squeeze(text(ty, source));
                let qualifiers = ["struct ", "union ", "enum "];
                if let Some(tag) = qualifiers.iter().find_map(|q| base.strip_prefix(q)) {
                    base = tag.split(['{', ' ']).next().unwrap_or(tag).to_owned();
                }
                self.fields.push(CField {
                    path,
                    c_type: format!("{base}{shape}{width}"),
                    line: node.start_position().row as u32 + 1,
                });
            }
        }
    }

    /// Append the fields with nested named structs expanded. `open` holds the
    /// structs being expanded, outermost first: one of them met again stays a
    /// field. Returns whether any part of the layout depends on the
    /// preprocessor.
    fn flatten<'a>(
        &'a self,
        all: &'a [Self],
        prefix: &str,
        open: &mut Vec<&'a Self>,
        out: &mut Vec<CField>,
    ) -> bool {
        const MAX_DEPTH: usize = 8;

        let mut conditional = self.conditional;
        open.push(self);
        for field in &self.fields {
            let (base, shape) = split_shape(&field.c_type);
            let nested = all
                .iter()
                .find(|s| s.names.iter().any(|name| name == base))
                .filter(|s| !s.fields.is_empty() && !shape.contains('*'))
                .filter(|s| !open.iter().any(|o| std::ptr::eq(*o, *s)))
                .filter(|_| open.len() <= MAX_DEPTH && out.len() < MAX_EXPANSION);
            match nested {
                Some(nested) => {
                    let prefix = format!("{prefix}{}{shape}.", field.path);
                    conditional |= nested.flatten(all, &prefix, open, out);
                }
                None => out.push(CField {
                    path: format!("{prefix}{}", field.path),
                    ..field.clone()
                }),
            }
        }
        open.pop();
        conditional
    }
}

fn squeeze(text: &str) -> String {
    let words: Vec<_> = text.split_whitespace().collect();
    words
        .join(" ")
        .replace(" [", "[")
        .replace("[ ", "[")
        .replace(" ]", "]")
        .replace("* ", "*")
        .replace(": ", ":")
}

/// `items[4].id` is the path `items` / any item / `id`.
fn c_json_path(path: &str) -> JsonPath {
    let mut out = Vec::new();
    for part in path.split('.') {
        let name = part.split('[').next().unwrap_or(part);
        out.push(PathSegment::Name(name.to_owned()));
        out.extend(part.matches('[').map(|_| PathSegment::ArrayItems));
    }
    JsonPath(out)
}

/// The coarse type the generic contract views show. The exact C spelling is
/// in [`QnxStructFact`], which is what layout comparison reads.
fn c_type_desc(c_type: &str) -> TypeDesc {
    if let Some(open) = c_type.find('[') {
        return TypeDesc::Array(Box::new(c_type_desc(&c_type[..open])));
    }
    let base = c_type.split(':').next().unwrap_or(c_type).trim();
    match base {
        "char" | "char*" | "const char*" => TypeDesc::String,
        "float" | "double" | "long double" => TypeDesc::Number,
        "bool" | "_Bool" => TypeDesc::Boolean,
        "size_t" | "ssize_t" | "off_t" | "time_t" | "pid_t" => TypeDesc::Integer,
        _ if base.ends_with('*') => TypeDesc::Unknown,
        _ if ["int", "uint"].iter().any(|kind| {
            base.strip_prefix(kind)
                .and_then(|rest| rest.strip_suffix("_t"))
                .is_some_and(|bits| !bits.is_empty() && bits.bytes().all(|b| b.is_ascii_digit()))
        }) =>
        {
            TypeDesc::Integer
        }
        _ if base.split(' ').all(|word| {
            matches!(
                word,
                "unsigned" | "signed" | "int" | "short" | "long" | "char"
            )
        }) =>
        {
            TypeDesc::Integer
        }
        _ => TypeDesc::Unknown,
    }
}

/// One field extracted from a payload schema.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedField {
    pub path: JsonPath,
    pub meta: FieldMeta,
    pub line: u32,
}

/// What went wrong parsing a `.proto` file. The sensor turns these
/// into `UnresolvedRecord`s so the coverage ledger can see the gap
/// instead of silently passing on a file the parser could not
/// analyse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtoParseDiagnostic {
    pub line: u32,
    pub kind: ProtoParseDiagnosticKind,
    pub message: String,
}

/// Diagnostic categories. The sensor can group / count by kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtoParseDiagnosticKind {
    /// A `message` line was not followed by `{` (e.g. truncated
    /// file, garbage between `message Name` and the body).
    MessageHeader,
    /// A `oneof` line was not followed by `{`.
    OneofHeader,
    /// The field's type expression could not be classified.
    UnparseableField,
    /// A line inside a message body that looked like a field
    /// declaration but did not match the `qualifier? type name = tag;`
    /// shape. The line was dropped.
    Skipped,
    /// Nested `message` depth exceeded the safety cap.
    NestingDepth,
}

/// Parse an Avro schema JSON string.
pub fn parse_avro_schema(content: &str) -> Option<ParsedPayloadSchema> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let obj = value.as_object()?;
    let is_record =
        obj.get("type").and_then(|t| t.as_str()) == Some("record") || obj.contains_key("fields");
    if !is_record {
        return None;
    }
    let name = obj
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("Payload")
        .to_string();
    let topic = obj
        .get("topic")
        .and_then(|t| t.as_str())
        .map(|s| s.to_string());
    let fields_arr = obj.get("fields").and_then(|f| f.as_array())?;

    let mut fields = Vec::new();
    flatten_avro_fields(fields_arr, &JsonPath(Vec::new()), &mut fields);
    Some(ParsedPayloadSchema {
        name,
        topic,
        fields,
        c_layout: None,
    })
}

fn flatten_avro_fields(
    fields_arr: &[serde_json::Value],
    parent_path: &JsonPath,
    out: &mut Vec<ParsedField>,
) {
    for (idx, f_val) in fields_arr.iter().enumerate() {
        let Some(f_obj) = f_val.as_object() else {
            continue;
        };
        let Some(field_name) = f_obj.get("name").and_then(|n| n.as_str()) else {
            continue;
        };
        let mut cur_path = parent_path.clone();
        cur_path.0.push(PathSegment::Name(field_name.to_string()));
        let type_val = f_obj.get("type");
        let (ty, nullable, nested_fields, is_array) = parse_avro_type(type_val);

        out.push(ParsedField {
            path: cur_path.clone(),
            meta: FieldMeta {
                ty,
                required: !nullable,
                nullable,
                enum_values: None,
            },
            line: (idx as u32) + 1,
        });

        if let Some(sub_fields) = nested_fields {
            if is_array {
                let mut array_path = cur_path.clone();
                array_path.0.push(PathSegment::ArrayItems);
                flatten_avro_fields(&sub_fields, &array_path, out);
            } else {
                flatten_avro_fields(&sub_fields, &cur_path, out);
            }
        }
    }
}

fn parse_avro_type(
    type_val: Option<&serde_json::Value>,
) -> (TypeDesc, bool, Option<Vec<serde_json::Value>>, bool) {
    let Some(val) = type_val else {
        return (TypeDesc::Unknown, false, None, false);
    };

    match val {
        serde_json::Value::String(s) => match s.as_str() {
            "string" => (TypeDesc::String, false, None, false),
            "int" | "long" => (TypeDesc::Integer, false, None, false),
            "float" | "double" => (TypeDesc::Number, false, None, false),
            "boolean" => (TypeDesc::Boolean, false, None, false),
            "bytes" => (TypeDesc::String, false, None, false),
            _ => (TypeDesc::Unknown, false, None, false),
        },
        serde_json::Value::Array(arr) => {
            // Union type, e.g. ["null", "string"]
            let nullable = arr.iter().any(|v| v.as_str() == Some("null"));
            let non_null = arr.iter().find(|v| v.as_str() != Some("null"));
            let (ty, _, sub, is_arr) = parse_avro_type(non_null);
            (ty, nullable, sub, is_arr)
        }
        serde_json::Value::Object(obj) => {
            let t = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if t == "record" {
                let sub = obj.get("fields").and_then(|f| f.as_array()).cloned();
                (TypeDesc::Object, false, sub, false)
            } else if t == "array" {
                let items = obj.get("items");
                let (item_ty, nullable, sub, _) = parse_avro_type(items);
                if sub.is_some() {
                    (
                        TypeDesc::Array(Box::new(TypeDesc::Object)),
                        nullable,
                        sub,
                        true,
                    )
                } else {
                    (TypeDesc::Array(Box::new(item_ty)), nullable, None, false)
                }
            } else {
                (TypeDesc::Unknown, false, None, false)
            }
        }
        _ => (TypeDesc::Unknown, false, None, false),
    }
}

/// Parse a JSON schema with `properties`.
pub fn parse_json_schema(content: &str) -> Option<ParsedPayloadSchema> {
    let value: serde_json::Value = serde_json::from_str(content).ok()?;
    let obj = value.as_object()?;
    let properties = obj.get("properties").and_then(|p| p.as_object())?;
    let title = obj
        .get("title")
        .or_else(|| obj.get("name"))
        .and_then(|v| v.as_str())
        .unwrap_or("Payload")
        .to_string();
    let topic = obj
        .get("topic")
        .and_then(|t| t.as_str())
        .map(|s| s.to_string());
    let required_set: BTreeSet<&str> = obj
        .get("required")
        .and_then(|r| r.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();

    let mut fields = Vec::new();
    flatten_json_schema_properties(
        properties,
        &required_set,
        &JsonPath(Vec::new()),
        &mut fields,
    );
    Some(ParsedPayloadSchema {
        name: title,
        topic,
        fields,
        c_layout: None,
    })
}

fn flatten_json_schema_properties(
    properties: &serde_json::Map<String, serde_json::Value>,
    parent_required: &BTreeSet<&str>,
    parent_path: &JsonPath,
    out: &mut Vec<ParsedField>,
) {
    for (idx, (prop_name, prop_val)) in properties.iter().enumerate() {
        let Some(p_obj) = prop_val.as_object() else {
            continue;
        };
        let mut cur_path = parent_path.clone();
        cur_path.0.push(PathSegment::Name(prop_name.clone()));

        let ty_str = p_obj.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let (ty, nullable) = match ty_str {
            "string" => (TypeDesc::String, false),
            "integer" => (TypeDesc::Integer, false),
            "number" => (TypeDesc::Number, false),
            "boolean" => (TypeDesc::Boolean, false),
            "object" => (TypeDesc::Object, false),
            "array" => (TypeDesc::Array(Box::new(TypeDesc::Unknown)), false),
            _ => (TypeDesc::Unknown, false),
        };
        let required = parent_required.contains(prop_name.as_str());

        out.push(ParsedField {
            path: cur_path.clone(),
            meta: FieldMeta {
                ty,
                required,
                nullable,
                enum_values: None,
            },
            line: (idx as u32) + 1,
        });

        if let Some(sub_props) = p_obj.get("properties").and_then(|p| p.as_object()) {
            let sub_req: BTreeSet<&str> = p_obj
                .get("required")
                .and_then(|r| r.as_array())
                .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            flatten_json_schema_properties(sub_props, &sub_req, &cur_path, out);
        } else if let Some(items) = p_obj.get("items").and_then(|i| i.as_object()) {
            if let Some(sub_props) = items.get("properties").and_then(|p| p.as_object()) {
                let mut array_path = cur_path.clone();
                array_path.0.push(PathSegment::ArrayItems);
                let sub_req: BTreeSet<&str> = items
                    .get("required")
                    .and_then(|r| r.as_array())
                    .map(|arr| arr.iter().filter_map(|v| v.as_str()).collect())
                    .unwrap_or_default();
                flatten_json_schema_properties(sub_props, &sub_req, &array_path, out);
            }
        }
    }
}

/// Parse Protobuf messages in `.proto` files into payload schemas.
///
/// The previous implementation was a single-pass line walker that
/// silently mis-parsed ordinary proto shapes: `optional string id`
/// became a field named `"string"`, `string id = 1; // the id` was
/// dropped, `oneof { … }` truncated the enclosing message, and an
/// empty `message Foo { }` was not emitted at all. The replacement
/// routes the file through the same comment-strip + line-continuation
/// join the gRPC provider parser already uses, then walks the bytes
/// with a small state machine that tracks `message` and `oneof` block
/// nesting, a per-message field buffer, and a depth cap. Diagnostics
/// for unparseable shapes are exposed via
/// [`parse_proto_messages_with_diagnostics`] so the sensor can
/// surface them through `ScanReport::unresolved`.
pub fn parse_proto_messages(content: &str) -> Vec<ParsedPayloadSchema> {
    parse_proto_messages_with_diagnostics(content).0
}

/// Maximum nested `message` depth the parser will descend into. The
/// parser pushes a frame per nested message; an adversarial file
/// that nests thousands of messages would otherwise blow the stack
/// and (worse) the recursion is unnecessary — proto disallows
/// non-trivial nesting in practice. 64 is a generous cap (a 64-level
/// deep `message` is unidiomatic proto, not real code) and matches
/// the depth most tree-sitter walkers use.
pub const MAX_PROTO_MESSAGE_DEPTH: u32 = 64;

/// Parse proto messages and return diagnostics for every shape the
/// parser could not classify. See [`parse_proto_messages`] for the
/// design notes; the diagnostics list is the extra output the
/// previous parser swallowed.
pub fn parse_proto_messages_with_diagnostics(
    content: &str,
) -> (Vec<ParsedPayloadSchema>, Vec<ProtoParseDiagnostic>) {
    let stripped = strip_comments(content, CommentSyntax::CStyle);
    let joined = join_continued_lines(&stripped);

    let mut parser = ProtoMessageParser::new(&joined);
    parser.run();
    (parser.messages, parser.diagnostics)
}

struct ProtoMessageParser<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: u32,
    messages: Vec<ParsedPayloadSchema>,
    diagnostics: Vec<ProtoParseDiagnostic>,
    /// Stack of open message frames plus marker frames for blocks
    /// that must be skipped past (`option { … }`, `extensions { … }`,
    /// anonymous `oneof` blocks). The innermost message is the
    /// field-collecting target.
    frames: Vec<Frame>,
    /// How many `Message` frames are currently open. Bounded by
    /// [`MAX_PROTO_MESSAGE_DEPTH`].
    message_depth: u32,
}

#[allow(dead_code)]
enum Frame {
    /// An open `message Foo { … }` whose fields we are collecting.
    Message {
        name: String,
        fields: Vec<ParsedField>,
        line: u32,
    },
    /// An `oneof Foo { … }` block — its inner fields are added to
    /// the enclosing `Message` frame, the closing `}` only pops
    /// this frame.
    Oneof,
    /// A brace-balanced block we don't otherwise care about
    /// (`option { … }`, `extensions 100 to 200 { … }`). Parser
    /// state does not change inside.
    Skip,
}

impl<'a> ProtoMessageParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            messages: Vec::new(),
            diagnostics: Vec::new(),
            frames: Vec::new(),
            message_depth: 0,
        }
    }

    fn run(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            // Track newlines for line-number math.
            if b == b'\n' {
                self.line += 1;
                self.pos += 1;
                continue;
            }
            if (b as char).is_ascii_whitespace() {
                self.pos += 1;
                continue;
            }
            // Top-level / outer keyword handling. These are
            // recognised at any nesting depth, not just the
            // outermost level, so an `option` inside a `message`
            // also matches.
            if starts_with_keyword(self.src, self.pos, "message") {
                self.parse_message_header();
                continue;
            }
            if starts_with_keyword(self.src, self.pos, "oneof") {
                self.parse_oneof_header();
                continue;
            }
            if b == b'}' {
                self.close_brace();
                continue;
            }
            if b == b';' {
                self.pos += 1;
                continue;
            }
            if b == b'{' {
                // Unbraced `{` (e.g. inside `option foo = { … };`).
                // Consume the balanced block, counting newlines.
                self.consume_balanced_block();
                continue;
            }
            // Inside a `Message` frame, try to parse a field
            // declaration. Outside a message, anything else is
            // top-level (service, rpc, syntax, package, …) which
            // `parse_proto_providers` already handles; here we just
            // skip the line.
            if self.in_message() {
                self.parse_field_or_skip();
            } else {
                self.skip_to_semicolon_or_newline();
            }
        }
        // Drain any frames that were never closed (truncated file).
        while let Some(frame) = self.frames.pop() {
            if let Frame::Message { name, fields, .. } = frame {
                self.messages.push(ParsedPayloadSchema {
                    name,
                    topic: None,
                    fields,
                    c_layout: None,
                });
            }
        }
    }

    fn in_message(&self) -> bool {
        // The innermost message frame is the field-collecting
        // target. A `oneof` block nested inside a message still
        // belongs to that message (the field-collecting frame is
        // the message two levels down), so look for a `Message`
        // frame in the stack, ignoring `Oneof` and `Skip` frames.
        self.frames
            .iter()
            .any(|f| matches!(f, Frame::Message { .. }))
    }

    fn innermost_message_mut(&mut self) -> Option<&mut Frame> {
        // Walk the stack top-down so a nested `message` inside an
        // outer `message` collects its fields into the inner one,
        // not the outer. The `Oneof` and `Skip` frames in between
        // are ignored.
        self.frames
            .iter_mut()
            .rev()
            .find(|f| matches!(f, Frame::Message { .. }))
    }

    fn parse_message_header(&mut self) {
        let start_line = self.line;
        self.pos += "message".len();
        self.skip_ws();
        let name = self.read_identifier();
        self.skip_ws();
        if self.peek() != Some(b'{') {
            self.diagnostics.push(ProtoParseDiagnostic {
                line: start_line,
                kind: ProtoParseDiagnosticKind::MessageHeader,
                message: format!("`message {}` not followed by `{{`", name),
            });
            // Skip to the next `;` or newline so the rest of the
            // file is still parseable.
            self.skip_to_semicolon_or_newline();
            return;
        }
        self.pos += 1; // consume `{`
        if self.message_depth >= MAX_PROTO_MESSAGE_DEPTH {
            self.diagnostics.push(ProtoParseDiagnostic {
                line: start_line,
                kind: ProtoParseDiagnosticKind::NestingDepth,
                message: format!(
                    "nested `message {}` exceeds depth cap {}",
                    name, MAX_PROTO_MESSAGE_DEPTH
                ),
            });
            // Skip the balanced block.
            self.consume_balanced_block_from_open_brace();
            return;
        }
        self.message_depth += 1;
        self.frames.push(Frame::Message {
            name,
            fields: Vec::new(),
            line: start_line,
        });
    }

    fn parse_oneof_header(&mut self) {
        let start_line = self.line;
        self.pos += "oneof".len();
        self.skip_ws();
        let _name = self.read_identifier();
        self.skip_ws();
        if self.peek() != Some(b'{') {
            self.diagnostics.push(ProtoParseDiagnostic {
                line: start_line,
                kind: ProtoParseDiagnosticKind::OneofHeader,
                message: format!("`oneof {}` not followed by `{{`", _name),
            });
            self.skip_to_semicolon_or_newline();
            return;
        }
        self.pos += 1; // consume `{`
        self.frames.push(Frame::Oneof);
    }

    fn close_brace(&mut self) {
        self.pos += 1;
        if let Some(frame) = self.frames.pop() {
            match frame {
                Frame::Message { name, fields, .. } => {
                    self.message_depth = self.message_depth.saturating_sub(1);
                    self.messages.push(ParsedPayloadSchema {
                        name,
                        topic: None,
                        fields,
                        c_layout: None,
                    });
                }
                Frame::Oneof | Frame::Skip => {}
            }
        }
    }

    /// Read `[qualifier] type-expr name = tag;` if the cursor is at
    /// a field declaration; otherwise skip the line and (best-effort)
    /// record a diagnostic.
    fn parse_field_or_skip(&mut self) {
        let start_line = self.line;
        // Skip qualifiers. `repeated` and (proto2) `optional` /
        // `required` are the canonical ones.
        let mut repeated = false;
        while let Some(kw) = self.peek_qualifier() {
            self.pos += kw.len();
            self.skip_ws();
            if kw == "repeated" {
                repeated = true;
            }
        }
        // Type expression: either `map<K, V>` (everything up to the
        // matching `>`) or a single identifier. The previous parser
        // only saw `split_whitespace` chunks, so a `map<string,
        // string>` token was opaque and the type-name field-name
        // split silently misfired.
        let type_desc = self.read_type_expression();
        if type_desc.is_none() {
            self.diagnostics.push(ProtoParseDiagnostic {
                line: start_line,
                kind: ProtoParseDiagnosticKind::UnparseableField,
                message: "field has no type expression".into(),
            });
            self.skip_to_semicolon_or_newline();
            return;
        }
        let inner_ty = type_desc.unwrap();
        self.skip_ws();
        let name = self.read_identifier();
        if name.is_empty() {
            self.diagnostics.push(ProtoParseDiagnostic {
                line: start_line,
                kind: ProtoParseDiagnosticKind::UnparseableField,
                message: "field is missing a name".into(),
            });
            self.skip_to_semicolon_or_newline();
            return;
        }
        self.skip_ws();
        // Expect `= <tag>`.
        if self.peek() != Some(b'=') {
            self.diagnostics.push(ProtoParseDiagnostic {
                line: start_line,
                kind: ProtoParseDiagnosticKind::UnparseableField,
                message: format!("field `{}` is missing `= <tag>`", name),
            });
            self.skip_to_semicolon_or_newline();
            return;
        }
        self.pos += 1; // consume `=`
        self.skip_ws();
        // Consume the tag (digits).
        let tag_start = self.pos;
        while let Some(b) = self.peek() {
            if (b as char).is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == tag_start {
            self.diagnostics.push(ProtoParseDiagnostic {
                line: start_line,
                kind: ProtoParseDiagnosticKind::UnparseableField,
                message: format!("field `{}` is missing a numeric tag", name),
            });
            self.skip_to_semicolon_or_newline();
            return;
        }
        self.skip_ws();
        // Options like `[deprecated = true]` may follow before `;`.
        // Skip them by consuming any `[ ... ]` block and continuing.
        if self.peek() == Some(b'[') {
            self.pos += 1;
            // Find the matching `]` (no nested brackets in proto
            // field options).
            while let Some(b) = self.peek() {
                if b == b']' {
                    self.pos += 1;
                    break;
                }
                self.pos += 1;
            }
            self.skip_ws();
        }
        if self.peek() == Some(b';') {
            self.pos += 1;
        }
        // Synthesise the field record. Repeated fields are wrapped
        // in `TypeDesc::Array` so the path carries `[]`.
        let ty = if repeated {
            TypeDesc::Array(Box::new(inner_ty))
        } else {
            inner_ty
        };
        let mut path = JsonPath(Vec::new());
        path.0.push(PathSegment::Name(name.clone()));
        if repeated {
            path.0.push(PathSegment::ArrayItems);
        }
        let field = ParsedField {
            path,
            meta: FieldMeta {
                ty,
                required: !repeated,
                nullable: false,
                enum_values: None,
            },
            line: start_line,
        };
        if let Some(Frame::Message { fields, .. }) = self.innermost_message_mut() {
            fields.push(field);
        }
    }

    /// Read a type expression: `map<K, V>` or a bare identifier.
    /// Returns `None` when the cursor is not at a type token.
    fn read_type_expression(&mut self) -> Option<TypeDesc> {
        if self.peek() == Some(b'm') && starts_with_keyword(self.src, self.pos, "map") {
            self.pos += "map".len();
            self.skip_ws();
            if self.peek() != Some(b'<') {
                // `map` without `<...>` is malformed; treat as the
                // bare type. The caller will see a `None` next round
                // (no name) and produce a diagnostic.
                return Some(TypeDesc::Unknown);
            }
            self.pos += 1; // consume `<`
                           // Read K (identifier).
            self.skip_ws();
            let _key = self.read_identifier();
            self.skip_ws();
            // Expect `,`.
            if self.peek() == Some(b',') {
                self.pos += 1;
            }
            self.skip_ws();
            let value = self.read_identifier();
            self.skip_ws();
            // Expect `>`.
            if self.peek() == Some(b'>') {
                self.pos += 1;
            }
            // `TypeDesc` has no `Map` variant, so the value type is
            // the best we can carry. The plan accepts Unknown here.
            return Some(classify_proto_type(&value));
        }
        // Bare identifier.
        let name = self.read_identifier();
        if name.is_empty() {
            None
        } else {
            Some(classify_proto_type(&name))
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_qualifier(&self) -> Option<&'static str> {
        for kw in ["repeated", "optional", "required"] {
            if starts_with_keyword(self.src, self.pos, kw) {
                // The qualifier must be followed by whitespace /
                // `;` / `}` to count — otherwise the word is part of
                // a longer identifier (e.g. a field name `repeated_id`).
                let after = self.pos + kw.len();
                let is_boundary = after >= self.bytes.len()
                    || !(self.bytes[after] as char).is_ascii_alphanumeric()
                    || self.bytes[after] == b'_';
                if is_boundary {
                    return Some(kw);
                }
            }
        }
        None
    }

    fn read_identifier(&mut self) -> String {
        let start = self.pos;
        while let Some(b) = self.peek() {
            let c = b as char;
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
                self.pos += 1;
            } else {
                break;
            }
        }
        std::str::from_utf8(&self.bytes[start..self.pos])
            .unwrap_or("")
            .to_string()
    }

    fn skip_ws(&mut self) {
        while let Some(b) = self.peek() {
            if (b as char).is_ascii_whitespace() {
                if b == b'\n' {
                    self.line += 1;
                }
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn skip_to_semicolon_or_newline(&mut self) {
        while let Some(b) = self.peek() {
            if b == b';' || b == b'\n' {
                if b == b';' {
                    self.pos += 1;
                } else {
                    self.line += 1;
                    self.pos += 1;
                }
                return;
            }
            self.pos += 1;
        }
    }

    fn consume_balanced_block(&mut self) {
        // Caller has not yet consumed the `{`. Walk forward to the
        // matching `}` using the shared brace balancer, counting
        // newlines so line numbers stay correct.
        if let Some(end) = find_matching_close(self.src, self.pos) {
            for j in self.pos..=end {
                if self.bytes[j] == b'\n' {
                    self.line += 1;
                }
            }
            self.pos = end + 1;
        } else {
            // Unbalanced — consume to EOF. Lines are counted in the
            // main loop.
            self.pos = self.bytes.len();
        }
    }

    fn consume_balanced_block_from_open_brace(&mut self) {
        // Used after a `message` / `oneof` header that has already
        // consumed its opening `{`. We need to skip the matching
        // close — the helper above takes the `{` position, so back
        // up one.
        if self.pos == 0 || self.bytes[self.pos - 1] != b'{' {
            return;
        }
        if let Some(end) = find_matching_close(self.src, self.pos - 1) {
            for j in self.pos..=end {
                if self.bytes[j] == b'\n' {
                    self.line += 1;
                }
            }
            self.pos = end + 1;
        } else {
            self.pos = self.bytes.len();
        }
    }
}

fn classify_proto_type(name: &str) -> TypeDesc {
    // Strip the leading dot of `.foo.Bar` and trailing dot
    // artifacts so `com.acme.orders.GetReq` falls back to Unknown
    // (a real reference, but the joiner is what resolves it).
    let bare = name.trim_start_matches('.').trim_end_matches('.');
    if bare.is_empty() {
        return TypeDesc::Unknown;
    }
    // If the type has a `.` in it, it is a package-qualified
    // reference to another message. The parser can only carry a
    // primitive `TypeDesc`, so Unknown is honest.
    if bare.contains('.') {
        return TypeDesc::Unknown;
    }
    match bare {
        "string" | "bytes" => TypeDesc::String,
        "bool" => TypeDesc::Boolean,
        "int32" | "int64" | "uint32" | "uint64" | "sint32" | "sint64" | "fixed32" | "fixed64"
        | "sfixed32" | "sfixed64" => TypeDesc::Integer,
        "float" | "double" => TypeDesc::Number,
        _ => TypeDesc::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `name: field type, ..` of each struct a header declares.
    fn c_structs(header: &str) -> Vec<String> {
        parse_c_structs(header)
            .into_iter()
            .map(|parsed| {
                let layout = parsed.c_layout.unwrap();
                let names = std::iter::once(parsed.name).chain(layout.aliases);
                let fields: Vec<_> = layout
                    .fields
                    .iter()
                    .map(|field| format!("{} {}", field.path, field.c_type))
                    .collect();
                format!(
                    "{}: {}",
                    names.collect::<Vec<_>>().join("/"),
                    fields.join(", ")
                )
            })
            .collect()
    }

    #[test]
    fn a_struct_is_known_by_its_tag_and_by_every_typedef() {
        assert_eq!(
            c_structs("typedef struct req { int a; } req_t;\n"),
            ["req_t/req: a int"]
        );
        assert_eq!(
            c_structs(
                "struct req { int a; };\ntypedef struct req req_t;\ntypedef struct req *req_p;\n"
            ),
            ["req/req_t: a int"]
        );
    }

    #[test]
    fn a_named_union_is_expanded_like_a_struct() {
        assert_eq!(
            c_structs(
                "union body { int a; char b[4]; };\nstruct msg { int type; union body u; };\n"
            ),
            [
                "body: a int, b char[4]",
                "msg: type int, u.a int, u.b char[4]"
            ]
        );
    }

    #[test]
    fn an_array_size_and_a_scalar_typedef_are_read_through_their_name() {
        assert_eq!(
            c_structs("#define LEN 16\ntypedef uint16_t reading_t;\nstruct msg { char name[LEN]; reading_t r[2]; other_t o; int x[MISSING]; };\n"),
            ["msg: name char[16], r uint16_t[2], o other_t, x int[MISSING]"]
        );
        assert_eq!(
            c_structs("#ifdef A\n#define LEN 16\n#else\n#define LEN 32\n#endif\nstruct msg { char name[LEN]; };\n"),
            ["msg: name char[LEN]"],
            "two values: the size is not known"
        );
    }

    #[test]
    fn test_parse_avro_schema() {
        let avsc = r#"{
            "type": "record",
            "name": "OrderCreated",
            "topic": "orders.events",
            "fields": [
                { "name": "order_id", "type": "string" },
                { "name": "amount", "type": "double" },
                { "name": "customer_id", "type": ["null", "string"] },
                {
                    "name": "items",
                    "type": {
                        "type": "array",
                        "items": {
                            "type": "record",
                            "name": "OrderItem",
                            "fields": [
                                { "name": "sku", "type": "string" },
                                { "name": "quantity", "type": "int" }
                            ]
                        }
                    }
                }
            ]
        }"#;

        let parsed = parse_avro_schema(avsc).expect("must parse avro schema");
        assert_eq!(parsed.name, "OrderCreated");
        assert_eq!(parsed.topic.as_deref(), Some("orders.events"));
        let field_names: Vec<String> = parsed.fields.iter().map(|f| f.path.to_string()).collect();
        assert_eq!(
            field_names,
            vec![
                "order_id",
                "amount",
                "customer_id",
                "items",
                "items[].sku",
                "items[].quantity"
            ]
        );
        let cust = parsed
            .fields
            .iter()
            .find(|f| f.path.to_string() == "customer_id")
            .unwrap();
        assert!(cust.meta.nullable);
        assert!(!cust.meta.required);
    }

    #[test]
    fn test_parse_json_schema() {
        let js = r#"{
            "$schema": "http://json-schema.org/draft-07/schema#",
            "title": "PaymentEvent",
            "topic": "payments",
            "type": "object",
            "properties": {
                "payment_id": { "type": "string" },
                "amount": { "type": "number" }
            },
            "required": ["payment_id"]
        }"#;

        let parsed = parse_json_schema(js).expect("must parse json schema");
        assert_eq!(parsed.name, "PaymentEvent");
        assert_eq!(parsed.topic.as_deref(), Some("payments"));
        let p_id = parsed
            .fields
            .iter()
            .find(|f| f.path.to_string() == "payment_id")
            .unwrap();
        assert!(p_id.meta.required);
        let amt = parsed
            .fields
            .iter()
            .find(|f| f.path.to_string() == "amount")
            .unwrap();
        assert!(!amt.meta.required);
    }

    #[test]
    fn test_parse_proto_messages() {
        let proto = r#"
        syntax = "proto3";
        package orders;

        message OrderSubmitted {
            string order_id = 1;
            int64 user_id = 2;
            repeated string tag_ids = 3;
        }
        "#;

        let schemas = parse_proto_messages(proto);
        assert_eq!(schemas.len(), 1);
        let s = &schemas[0];
        assert_eq!(s.name, "OrderSubmitted");
        let field_names: Vec<String> = s.fields.iter().map(|f| f.path.to_string()).collect();
        assert_eq!(field_names, vec!["order_id", "user_id", "tag_ids[]"]);
    }

    #[test]
    fn parses_c_typedef_struct_fields_in_declaration_order() {
        let schemas =
            parse_c_structs("typedef struct sensor_msg { int type; char value[8]; } sensor_msg_t;");
        assert_eq!(schemas.len(), 1);
        assert_eq!(schemas[0].name, "sensor_msg_t");
        let names: Vec<String> = schemas[0]
            .fields
            .iter()
            .map(|field| field.path.to_string())
            .collect();
        assert_eq!(names, vec!["type", "value"]);
        assert!(schemas[0]
            .fields
            .iter()
            .all(|field| field.meta.ty != TypeDesc::Unknown));
        assert!(matches!(schemas[0].fields[1].meta.ty, TypeDesc::Array(_)));
    }

    #[test]
    fn parses_multiple_c_typedef_structs_from_one_header() {
        let schemas = parse_c_structs(
            "typedef struct { int first; } first_t;\ntypedef struct second { char second; } second_t;",
        );
        assert_eq!(
            schemas
                .iter()
                .map(|schema| schema.name.as_str())
                .collect::<Vec<_>>(),
            vec!["first_t", "second_t"]
        );
    }

    #[test]
    fn marks_c_structs_with_preprocessor_branches_conditional() {
        let schemas = parse_c_structs(
            "typedef struct {\n#if defined(QNX_TARGET)\n int qnx_value;\n#else\n int host_value;\n#endif\n} message_t;",
        );
        assert_eq!(schemas.len(), 1);
        assert!(schemas[0].c_layout.as_ref().unwrap().conditional);
        assert_eq!(
            schemas[0]
                .fields
                .iter()
                .map(|field| field.path.to_string())
                .collect::<Vec<_>>(),
            vec!["qnx_value", "host_value"]
        );
    }

    #[test]
    fn parses_nested_c_struct_and_union_paths() {
        let schemas = parse_c_structs(
            "typedef struct { struct { int type; int subtype; } hdr; union { int value; char bytes[4]; } data; } msg_t;",
        );
        assert_eq!(schemas.len(), 1);
        let paths = schemas[0]
            .fields
            .iter()
            .map(|field| field.path.to_string())
            .collect::<Vec<_>>();
        assert!(paths.contains(&"hdr.type".to_owned()), "{paths:?}");
        assert!(paths.contains(&"hdr.subtype".to_owned()), "{paths:?}");
        assert!(paths.contains(&"data.value".to_owned()), "{paths:?}");
        assert!(paths.contains(&"data.bytes".to_owned()), "{paths:?}");
    }

    /// `(conditional, ["path: c_type", ..])` of the last struct.
    fn layout(header: &str) -> (bool, Vec<String>) {
        let schema = parse_c_structs(header).pop().expect("a struct");
        let layout = schema.c_layout.expect("a C layout");
        let fields = layout.fields.iter();
        (
            layout.conditional,
            fields
                .map(|f| format!("{}: {}", f.path, f.c_type))
                .collect(),
        )
    }

    #[test]
    fn an_include_guard_does_not_make_a_struct_conditional() {
        let (conditional, _) =
            layout("#ifndef A_H\n#define A_H\ntypedef struct { int a; } a_t;\n#endif\n");
        assert!(!conditional);
    }

    #[test]
    fn the_c_layout_keeps_widths_pointers_and_array_sizes() {
        let (_, fields) = layout(
            "struct req { const struct iovec *iov; uint8_t a , b [ 4 ][2]; unsigned int f : 3; };",
        );
        assert_eq!(
            fields,
            [
                "iov: const struct iovec*",
                "a: uint8_t",
                "b: uint8_t[4][2]",
                "f: unsigned int:3"
            ]
            .map(|f| f.replace("const struct ", ""))
        );
        let schema = parse_c_structs("struct req { uint16_t a; };")
            .pop()
            .unwrap();
        assert_eq!(schema.name, "req");
        assert_eq!(schema.fields[0].meta.ty, TypeDesc::Integer);
    }

    /// A change to `hdr_t` moves the bytes of every message that embeds it.
    #[test]
    fn an_embedded_struct_of_the_same_header_is_expanded() {
        let (conditional, fields) = layout(
            "typedef struct {\n int type;\n#ifdef X\n int x;\n#endif\n} hdr_t;\ntypedef struct { hdr_t hdr; hdr_t old[2]; hdr_t *next; } msg_t;",
        );
        assert!(conditional, "the embedded layout is conditional");
        assert_eq!(
            fields,
            [
                "hdr.type: int",
                "hdr.x: int",
                "old[2].type: int",
                "old[2].x: int",
                "next: hdr_t*"
            ]
        );
    }

    /// Only broken code has a struct inside itself. Expanding it would multiply
    /// its fields at every level until memory runs out.
    #[test]
    fn a_struct_that_contains_itself_is_not_expanded_again() {
        assert_eq!(
            c_structs("struct a { int x; struct a p; struct a q; };"),
            ["a: x int, p a, q a"]
        );
        assert_eq!(
            c_structs("struct a { struct b l; struct b r; };\nstruct b { struct a up; };"),
            ["a: l.up a, r.up a", "b: up.l b, up.r b"]
        );
    }

    #[test]
    fn the_expansion_of_nested_structs_has_a_limit() {
        let mut header = String::from("struct s0 { int a; int b; int c; int d; };\n");
        for level in 1..8 {
            let inner = level - 1;
            header.push_str(&format!(
                "struct s{level} {{ struct s{inner} a, b, c, d; }};\n"
            ));
        }
        let largest = parse_c_structs(&header)
            .iter()
            .map(|parsed| parsed.fields.len())
            .max();
        assert!(largest < Some(MAX_EXPANSION + 100), "{largest:?}");
    }
}
