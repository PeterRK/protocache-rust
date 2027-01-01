use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{Read, Write};

use prost::Message;
use prost_types::compiler::{CodeGeneratorRequest, CodeGeneratorResponse, code_generator_response};
use prost_types::{
    DescriptorProto, EnumDescriptorProto, FieldDescriptorProto, FileDescriptorProto,
    field_descriptor_proto::{Label, Type},
};
use protocache_extension::reflection::validate_write_shape;

const SUPPORTED_FEATURES: u64 = code_generator_response::Feature::Proto3Optional as u64;

#[derive(Clone)]
enum AliasTarget {
    BoolArray,
    Array,
    Map,
}

#[derive(Default)]
struct Registry<'a> {
    rust_types: HashMap<String, String>,
    packages: HashMap<String, String>,
    module_names: HashMap<String, String>,
    source_files: HashMap<String, String>,
    mutable_names: HashMap<String, String>,
    map_entries: HashMap<String, &'a DescriptorProto>,
    aliases: HashMap<String, AliasTarget>,
    alias_values: HashMap<String, &'a str>,
    recursive_aliases: HashSet<String>,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum OutputKind {
    Readonly,
    Extra,
}

struct Context<'a, 'b> {
    registry: &'a Registry<'b>,
    package: &'a str,
    file: &'a str,
    kind: OutputKind,
}

impl<'a, 'b> std::ops::Deref for Context<'a, 'b> {
    type Target = Registry<'b>;

    fn deref(&self) -> &Self::Target {
        self.registry
    }
}

fn main() {
    let mut input = Vec::new();
    if std::io::stdin().read_to_end(&mut input).is_err() {
        emit_error("failed to read CodeGeneratorRequest");
        return;
    }

    let request = match CodeGeneratorRequest::decode(input.as_slice()) {
        Ok(request) => request,
        Err(err) => {
            emit_error(&format!("failed to decode CodeGeneratorRequest: {err}"));
            return;
        }
    };

    let response = match generate_response(&request) {
        Ok(response) => response,
        Err(err) => {
            emit_error(&err);
            return;
        }
    };

    let mut output = Vec::new();
    if response.encode(&mut output).is_err() || std::io::stdout().write_all(&output).is_err() {
        emit_error("failed to write CodeGeneratorResponse");
    }
}

fn generate_response(request: &CodeGeneratorRequest) -> Result<CodeGeneratorResponse, String> {
    let extra = request.parameter.as_deref() == Some("extra");
    let registry = build_registry(&request.proto_file);
    let files: HashSet<_> = request.file_to_generate.iter().cloned().collect();
    let mut response = CodeGeneratorResponse {
        supported_features: Some(SUPPORTED_FEATURES),
        ..Default::default()
    };
    let mut selected = Vec::new();

    for proto in &request.proto_file {
        let proto_name = proto.name.as_deref().unwrap_or_default();
        if !files.contains(proto_name) {
            continue;
        }
        if proto.syntax() != "proto3" {
            return Err(format!("ProtoCache requires proto3: {proto_name}"));
        }
        for message in &proto.message_type {
            validate_message(message, &registry, &package_prefix(proto.package()))?;
        }
        let content = generate_file(proto, &registry, OutputKind::Readonly)
            .map_err(|err| format!("failed to generate {proto_name}: {err}"))?;
        response.file.push(code_generator_response::File {
            name: Some(convert_filename(proto_name)),
            insertion_point: None,
            content: Some(content),
            generated_code_info: None,
        });
        let extra_file_index = if extra {
            let content = generate_file(proto, &registry, OutputKind::Extra)
                .map_err(|err| format!("failed to generate extra for {proto_name}: {err}"))?;
            response.file.push(code_generator_response::File {
                name: Some(convert_ex_filename(proto_name)),
                insertion_point: None,
                content: Some(content),
                generated_code_info: None,
            });
            Some(response.file.len() - 1)
        } else {
            None
        };
        selected.push((proto, extra_file_index));
    }
    if selected.len() > 1 {
        response.file.push(code_generator_response::File {
            name: Some("pcrs-mod.rs".to_owned()),
            content: Some(generate_bundle(selected, &registry, &response.file)?),
            ..Default::default()
        });
    }
    Ok(response)
}

#[derive(Default)]
struct PackageModule<'a> {
    files: Vec<&'a FileDescriptorProto>,
    children: BTreeMap<&'a str, PackageModule<'a>>,
}

fn generate_bundle(
    mut files: Vec<(&FileDescriptorProto, Option<usize>)>,
    registry: &Registry<'_>,
    generated_files: &[code_generator_response::File],
) -> Result<String, String> {
    let mut root = PackageModule::default();
    files.sort_by_key(|(file, _)| file.name());
    for (file, _) in &files {
        let mut module = &mut root;
        for part in registry.module_path(file.package()) {
            module = module.children.entry(part).or_default();
        }
        module.files.push(file);
    }
    let mut out = String::from(
        "// @generated by protoc-gen-pcrs.\n// Include this combined entry instead of the individual bindings.\n",
    );
    generate_package_module(&mut out, &root, registry, 0)?;
    for (_, extra_file_index) in files {
        if let Some(index) = extra_file_index {
            out.push_str(generated_files[index].content());
        }
    }
    Ok(out)
}

fn generate_package_module(
    out: &mut String,
    module: &PackageModule<'_>,
    registry: &Registry<'_>,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    if !module.files.is_empty() {
        writeln!(out, "{pad}use protocache_core::{{ArrayView, BoolArray, EnumValue, FieldDecode, FieldView, MapView, MessageView, ScalarArray, StringView, ViewArray, ViewMap}};\n").unwrap();
        for file in &module.files {
            generate_readonly_definitions(out, registry, file, indent)?;
        }
    }
    for (name, child) in &module.children {
        writeln!(out, "{pad}pub mod {name} {{").unwrap();
        generate_package_module(out, child, registry, indent + 1)?;
        writeln!(out, "{pad}}} // mod {name}").unwrap();
    }
    Ok(())
}

fn generate_readonly_definitions(
    out: &mut String,
    registry: &Registry<'_>,
    file: &FileDescriptorProto,
    indent: usize,
) -> Result<(), String> {
    let context = Context {
        registry,
        package: file.package(),
        file: file.name(),
        kind: OutputKind::Readonly,
    };
    for item in file
        .enum_type
        .iter()
        .filter(|e| !e.options.as_ref().is_some_and(|o| o.deprecated()))
    {
        let full = format!("{}.{}", package_prefix(file.package()), item.name());
        generate_enum(out, item, &registry.rust_types[&full], indent);
    }
    for message in &file.message_type {
        generate_message(
            out,
            &context,
            message,
            file.package(),
            None,
            indent,
            OutputKind::Readonly,
        )?;
    }
    Ok(())
}

fn validate_message(
    message: &DescriptorProto,
    registry: &Registry<'_>,
    parent: &str,
) -> Result<(), String> {
    if message
        .options
        .as_ref()
        .is_some_and(|o| o.deprecated() || o.map_entry())
    {
        return Ok(());
    }
    let name = format!("{parent}.{}", message.name());
    validate_write_shape(&name, message).map_err(|e| format!("schema validation failed: {e:?}"))?;
    let mut numbers = HashSet::new();
    let mut names = HashSet::new();
    for field in &message.field {
        if !numbers.insert(field.number()) || !names.insert(field.name()) {
            return Err(format!(
                "invalid or duplicate field in {name}: {}",
                field.name()
            ));
        }
        if field.options.as_ref().is_some_and(|o| o.deprecated()) {
            continue;
        }
        let value = if let Some(entry) = registry.map_entries.get(field.type_name()) {
            let [key, value] = entry.field.as_slice() else {
                return Err(format!("invalid map entry in {name}"));
            };
            mutable_key_type(key)?;
            value
        } else {
            field
        };
        if registry.recursive_aliases.contains(value.type_name()) {
            return Err(format!(
                "recursive container alias {} in {name}.{}",
                value.type_name(),
                field.name()
            ));
        }
        match value.r#type.and_then(|t| Type::try_from(t).ok()) {
            None | Some(Type::Group) => {
                return Err(format!(
                    "unsupported field type in {name}: {}",
                    field.name()
                ));
            }
            Some(Type::Message | Type::Enum)
                if !registry.rust_types.contains_key(value.type_name()) =>
            {
                return Err(format!(
                    "unavailable type {} in {name}.{}",
                    value.type_name(),
                    field.name()
                ));
            }
            _ => {}
        }
    }
    for nested in &message.nested_type {
        validate_message(nested, registry, &name)?;
    }
    Ok(())
}

fn emit_error(message: &str) {
    let response = CodeGeneratorResponse {
        error: Some(message.to_owned()),
        supported_features: Some(SUPPORTED_FEATURES),
        file: Vec::new(),
    };
    let mut output = Vec::new();
    let _ = response.encode(&mut output);
    let _ = std::io::stdout().write_all(&output);
}

fn convert_filename(name: &str) -> String {
    match name.rfind('.') {
        Some(pos) => format!("{}.pc.rs", &name[..pos]),
        None => format!("{name}.pc.rs"),
    }
}

fn convert_ex_filename(name: &str) -> String {
    match name.rfind('.') {
        Some(pos) => format!("{}.pc-ex.rs", &name[..pos]),
        None => format!("{name}.pc-ex.rs"),
    }
}

fn build_registry(files: &[FileDescriptorProto]) -> Registry<'_> {
    let mut registry = Registry {
        module_names: package_module_names(files),
        ..Default::default()
    };
    for file in files {
        let package = file.package();
        for item in file
            .enum_type
            .iter()
            .filter(|e| !e.options.as_ref().is_some_and(|o| o.deprecated()))
        {
            let full = format!("{}.{}", package_prefix(package), item.name());
            registry.packages.insert(full.clone(), package.to_owned());
            registry.rust_types.insert(
                format!("{}.{}", package_prefix(package), item.name()),
                item.name().to_owned(),
            );
        }
        for message in &file.message_type {
            collect_message_types(&mut registry, file, None, message);
        }
    }
    // Each container alias has one value type. Follow only uninterrupted alias
    // chains. A regular message gives recursion a concrete Rust type.
    let mut checked = HashSet::new();
    for start in registry.alias_values.keys() {
        let mut path = HashSet::new();
        let mut name = start.as_str();
        while let Some(&next) = registry.alias_values.get(name) {
            if checked.contains(name) || !path.insert(name) {
                if path.contains(name) || registry.recursive_aliases.contains(name) {
                    registry
                        .recursive_aliases
                        .extend(path.iter().map(|&s| s.to_owned()));
                }
                break;
            }
            name = next;
        }
        checked.extend(path);
    }
    assign_unique_names(&mut registry);
    registry
}

// These names are imported or used unqualified by readonly bindings.
const RUNTIME_NAMES: &[&str] = &[
    "ArrayView",
    "BoolArray",
    "EnumValue",
    "FieldDecode",
    "FieldView",
    "MapView",
    "MessageView",
    "ScalarArray",
    "StringView",
    "ViewArray",
    "ViewMap",
    "Option",
    "Result",
    "Box",
    "Vec",
    "String",
    "usize",
    "i32",
    "u32",
    "i64",
    "u64",
    "u8",
    "f32",
    "f64",
    "bool",
    "str",
    "protocache_core",
];

fn package_prefixes(package: &str) -> impl Iterator<Item = &str> {
    package
        .match_indices('.')
        .map(|(end, _)| &package[..end])
        .chain(std::iter::once(package))
        .filter(|prefix| !prefix.is_empty())
}

impl Registry<'_> {
    fn module_path<'a>(&'a self, package: &str) -> Vec<&'a str> {
        package_prefixes(package)
            .map(|prefix| self.module_names[prefix].as_str())
            .collect()
    }
}

fn package_module_names(files: &[FileDescriptorProto]) -> HashMap<String, String> {
    let mut children = BTreeMap::<&str, HashSet<&str>>::new();
    for file in files {
        for prefix in package_prefixes(file.package()) {
            let (parent, part) = prefix.rsplit_once('.').unwrap_or(("", prefix));
            children.entry(parent).or_default().insert(part);
        }
    }
    let mut modules = HashMap::new();
    for (parent, parts) in children {
        for &part in &parts {
            let mut name = rust_member_name(part, parts.iter().copied());
            if RUNTIME_NAMES.contains(&part) {
                name.push('_');
                while parts.contains(name.as_str()) {
                    name.push('_');
                }
            }
            let full = if parent.is_empty() {
                part.to_owned()
            } else {
                format!("{parent}.{part}")
            };
            modules.insert(full, name);
        }
    }
    modules
}

// Preserve existing names unless two protobuf definitions share a Rust name.
// Reserve all original names before assigning deterministic alternatives.
fn assign_unique_names(registry: &mut Registry<'_>) {
    let mut groups = BTreeMap::<(String, String), Vec<String>>::new();
    for (full, name) in &registry.rust_types {
        groups
            .entry((registry.packages[full].clone(), name.clone()))
            .or_default()
            .push(full.clone());
    }
    let module_names: HashSet<_> = registry
        .module_names
        .iter()
        .map(|(path, name)| {
            (
                path.rsplit_once('.')
                    .map_or("", |(parent, _)| parent)
                    .to_owned(),
                name.clone(),
            )
        })
        .collect();
    let mut reserved = groups.keys().cloned().collect::<HashSet<_>>();
    reserved.extend(module_names.iter().cloned());
    for package in registry.packages.values() {
        for name in RUNTIME_NAMES {
            reserved.insert((package.clone(), (*name).to_owned()));
        }
    }
    for ((package, default_name), mut types) in groups {
        if types.len() < 2
            && !RUNTIME_NAMES.contains(&default_name.as_str())
            && rust_member_name(&default_name, std::iter::empty()) == default_name
            && !module_names.contains(&(package.clone(), default_name.clone()))
        {
            continue;
        }
        types.sort();
        for full in types {
            let local = full.trim_start_matches('.');
            let local = if package.is_empty() {
                local
            } else {
                &local[package.len() + 1..]
            };
            let base = local.replace('.', "_");
            let mut name = base.clone();
            let mut suffix = 2;
            while !reserved.insert((package.clone(), name.clone())) {
                name = format!("{base}_{suffix}");
                suffix += 1;
            }
            registry.rust_types.insert(full, name);
        }
    }
    // Mutable types are re-exported at the inclusion scope, alongside global
    // readonly definitions and the outermost protobuf package modules.
    let root_names = registry
        .rust_types
        .iter()
        .filter_map(|(full, name)| {
            let package = &registry.packages[full];
            if package.is_empty() {
                Some(name.clone())
            } else {
                registry
                    .module_path(package)
                    .first()
                    .map(|s| (*s).to_owned())
            }
        })
        .collect::<HashSet<_>>();
    let mut groups = BTreeMap::<String, Vec<String>>::new();
    for full in registry.mutable_names.keys() {
        groups
            .entry(format!("{}Mutable", registry.rust_types[full]))
            .or_default()
            .push(full.clone());
    }
    let mut reserved = groups.keys().cloned().collect::<HashSet<_>>();
    reserved.extend(root_names.iter().cloned());
    for (default_name, mut types) in groups {
        types.sort();
        if types.len() == 1 && !root_names.contains(&default_name) {
            registry
                .mutable_names
                .insert(types.pop().unwrap(), default_name);
            continue;
        }
        for full in types {
            let base = format!("{}Mutable", full.trim_start_matches('.').replace('.', "_"));
            let mut name = base.clone();
            let mut suffix = 2;
            while !reserved.insert(name.clone()) {
                name = format!("{base}_{suffix}");
                suffix += 1;
            }
            registry.mutable_names.insert(full, name);
        }
    }
}

fn collect_message_types<'a>(
    registry: &mut Registry<'a>,
    file: &FileDescriptorProto,
    parent: Option<&str>,
    message: &'a DescriptorProto,
) {
    let package = file.package();
    let full = if let Some(parent) = parent {
        format!("{parent}.{}", message.name())
    } else {
        format!("{}.{}", package_prefix(package), message.name())
    };
    if message
        .options
        .as_ref()
        .is_some_and(|o| o.deprecated() || o.map_entry())
        || message
            .field
            .iter()
            .all(|f| f.options.as_ref().is_some_and(|o| o.deprecated()))
    {
        return;
    }
    let is_alias =
        matches!(message.field.as_slice(), [f] if f.name() == "_" && f.label() == Label::Repeated);
    registry.packages.insert(full.clone(), package.to_owned());
    registry
        .source_files
        .insert(full.clone(), file.name().to_owned());
    registry.mutable_names.insert(full.clone(), String::new());
    registry.rust_types.insert(
        full.clone(),
        flatten_name(&full, package, is_alias, parent.is_some()),
    );

    for nested in &message.nested_type {
        let nested_full = format!("{full}.{}", nested.name());
        if nested
            .options
            .as_ref()
            .and_then(|o| o.map_entry)
            .unwrap_or(false)
        {
            registry.map_entries.insert(nested_full, nested);
            continue;
        }
        collect_message_types(registry, file, Some(&full), nested);
    }

    for item in message
        .enum_type
        .iter()
        .filter(|e| !e.options.as_ref().is_some_and(|o| o.deprecated()))
    {
        let enum_full = format!("{full}.{}", item.name());
        registry
            .packages
            .insert(enum_full.clone(), package.to_owned());
        registry
            .rust_types
            .insert(enum_full, item.name().to_owned());
    }

    if is_alias {
        let field = &message.field[0];
        let target = if registry.map_entries.contains_key(field.type_name()) {
            AliasTarget::Map
        } else if field.r#type() == Type::Bool {
            AliasTarget::BoolArray
        } else {
            AliasTarget::Array
        };
        let value = registry
            .map_entries
            .get(field.type_name())
            .and_then(|entry| entry.field.get(1))
            .unwrap_or(field);
        if value.r#type() == Type::Message {
            registry
                .alias_values
                .insert(full.clone(), value.type_name());
        }
        registry.aliases.insert(full, target);
    }
}

fn generate_file(
    file: &FileDescriptorProto,
    registry: &Registry,
    kind: OutputKind,
) -> Result<String, String> {
    let context = Context {
        registry,
        package: file.package(),
        file: file.name(),
        kind,
    };
    let registry = &context;
    let extra_module = extra_module_name(file.name());
    let mut out = String::new();
    out.push_str("// @generated by protoc-gen-pcrs.\n");
    if kind == OutputKind::Extra {
        out.push_str("// Requires the corresponding .pc.rs file to be included first.\n");
        writeln!(&mut out, "mod {extra_module} {{").unwrap();
    }

    if kind == OutputKind::Readonly && !file.package().is_empty() {
        for part in registry.module_path(file.package()) {
            writeln!(&mut out, "pub mod {part} {{").unwrap();
        }
        out.push('\n');
        let pad = "    ".repeat(package_depth(file.package()));
        writeln!(
            &mut out,
            "{pad}use protocache_core::{{ArrayView, BoolArray, EnumValue, FieldDecode, FieldView, MapView, MessageView, ScalarArray, StringView, ViewArray, ViewMap}};\n"
        )
        .unwrap();
    } else {
        match kind {
            OutputKind::Readonly => {
                out.push_str("use protocache_core::{ArrayView, BoolArray, EnumValue, FieldDecode, FieldView, MapView, MessageView, ScalarArray, StringView, ViewArray, ViewMap};\n\n");
            }
            OutputKind::Extra => {
                out.push_str("use protocache_core::{ArrayView, Buffer, EnumValue, FieldView, MutableError, Unit, serialize_message_at};\n");
                out.push_str("use protocache_core::mutable::{LazyMessage, MutableArray, MutableArrayElement, MutableField, MutableMap, MutableMessage};\n\n");
            }
        }
    }

    let indent = if kind == OutputKind::Readonly {
        package_depth(file.package())
    } else {
        0
    };
    if kind == OutputKind::Readonly {
        generate_readonly_definitions(&mut out, registry, file, indent)?;
    } else {
        for message in &file.message_type {
            generate_message(
                &mut out,
                registry,
                message,
                file.package(),
                None,
                indent,
                kind,
            )?;
        }
    }

    if kind == OutputKind::Readonly && !file.package().is_empty() {
        for part in registry.module_path(file.package()).into_iter().rev() {
            writeln!(&mut out, "}} // mod {part}").unwrap();
        }
    }
    if kind == OutputKind::Extra {
        writeln!(&mut out, "}} // mod {extra_module}").unwrap();
        let mut names = registry
            .mutable_names
            .iter()
            .filter(|(full, _)| registry.source_files[*full] == file.name())
            .map(|(_, name)| name.as_str())
            .collect::<Vec<_>>();
        names.sort_unstable();
        if !names.is_empty() {
            writeln!(
                &mut out,
                "pub use {extra_module}::{{{}}};",
                names.join(", ")
            )
            .unwrap();
        }
    }
    Ok(out)
}

fn extra_module_name(file: &str) -> String {
    let mut name = String::from("__pcrs_extra_");
    for byte in file.bytes() {
        if byte.is_ascii_alphanumeric() {
            name.push(char::from(byte));
        } else {
            write!(&mut name, "_{byte:02x}").unwrap();
        }
    }
    name
}

fn rust_member_name<'a>(name: &str, siblings: impl Iterator<Item = &'a str>) -> String {
    match name {
        // These path keywords cannot be written as raw identifiers.
        "self" | "Self" | "super" | "crate" | "_" => {
            let occupied: HashSet<_> = siblings.collect();
            let mut candidate = format!("{name}_");
            while occupied.contains(candidate.as_str()) {
                candidate.push('_');
            }
            candidate
        }
        "as" | "async" | "await" | "break" | "const" | "continue" | "dyn" | "else" | "enum"
        | "extern" | "false" | "fn" | "for" | "if" | "impl" | "in" | "let" | "loop" | "match"
        | "mod" | "move" | "mut" | "pub" | "ref" | "return" | "static" | "struct" | "trait"
        | "true" | "type" | "unsafe" | "use" | "where" | "while" | "abstract" | "become"
        | "box" | "do" | "final" | "gen" | "macro" | "override" | "priv" | "try" | "typeof"
        | "unsized" | "virtual" | "yield" => {
            format!("r#{name}")
        }
        _ => name.to_owned(),
    }
}

fn generate_enum(out: &mut String, item: &EnumDescriptorProto, rust_name: &str, indent: usize) {
    let pad = "    ".repeat(indent);
    writeln!(out, "{pad}#[derive(Clone, Copy, Debug, Eq, PartialEq)]").unwrap();
    writeln!(out, "{pad}#[allow(non_camel_case_types)]").unwrap();
    writeln!(out, "{pad}#[repr(i32)]").unwrap();
    writeln!(out, "{pad}pub enum {rust_name} {{").unwrap();
    let mut primary = HashMap::new();
    let mut aliases = Vec::new();
    for value in &item.value {
        let name = rust_member_name(value.name(), item.value.iter().map(|v| v.name()));
        match primary.entry(value.number()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                writeln!(out, "{pad}    {name} = {},", value.number()).unwrap();
                entry.insert(name);
            }
            std::collections::hash_map::Entry::Occupied(entry) => {
                aliases.push((name, entry.get().clone()));
            }
        }
    }
    writeln!(out, "{pad}}}\n").unwrap();
    if !aliases.is_empty() {
        writeln!(out, "{pad}#[allow(non_upper_case_globals)]").unwrap();
        writeln!(out, "{pad}impl {rust_name} {{").unwrap();
        for (alias, variant) in aliases {
            writeln!(out, "{pad}    pub const {alias}: Self = Self::{variant};").unwrap();
        }
        writeln!(out, "{pad}}}\n").unwrap();
    }
}

fn generate_message(
    out: &mut String,
    registry: &Context<'_, '_>,
    message: &DescriptorProto,
    package: &str,
    parent: Option<&str>,
    indent: usize,
    kind: OutputKind,
) -> Result<(), String> {
    let full = if let Some(parent) = parent {
        format!("{parent}.{}", message.name())
    } else {
        format!("{}.{}", package_prefix(package), message.name())
    };

    if !registry.rust_types.contains_key(&full) {
        return Ok(());
    }
    if kind == OutputKind::Readonly {
        for item in message
            .enum_type
            .iter()
            .filter(|e| !e.options.as_ref().is_some_and(|o| o.deprecated()))
        {
            let enum_full = format!("{full}.{}", item.name());
            generate_enum(out, item, &registry.rust_types[&enum_full], indent);
        }
    }
    for nested in &message.nested_type {
        if nested
            .options
            .as_ref()
            .and_then(|o| o.map_entry)
            .unwrap_or(false)
        {
            continue;
        }
        generate_message(out, registry, nested, package, Some(&full), indent, kind)?;
    }

    match kind {
        OutputKind::Readonly => {
            if registry.aliases.contains_key(&full) {
                generate_alias_readonly(out, registry, message, &full, indent)?;
            } else {
                generate_regular_message(out, registry, message, &full, indent)?;
            }
        }
        OutputKind::Extra => {
            if registry.aliases.contains_key(&full) {
                generate_alias_extra(out, registry, message, &full, indent)?;
            } else {
                generate_mutable_message(out, registry, message, &full, indent)?;
            }
        }
    }
    Ok(())
}

fn generate_alias_readonly(
    out: &mut String,
    registry: &Context<'_, '_>,
    message: &DescriptorProto,
    full: &str,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    let rust_name = registry
        .rust_types
        .get(full)
        .ok_or_else(|| format!("missing alias rust name for {full}"))?;
    let target = registry
        .aliases
        .get(full)
        .ok_or_else(|| format!("missing alias target for {full}"))?;

    let view_type = match target {
        AliasTarget::BoolArray => "StringView",
        AliasTarget::Array => "ArrayView",
        AliasTarget::Map => "MapView",
    };

    writeln!(out, "{pad}#[derive(Clone, Copy, Debug)]").unwrap();
    writeln!(out, "{pad}pub struct {rust_name}<'a> {{").unwrap();
    writeln!(out, "{pad}    view: {view_type}<'a>,").unwrap();
    writeln!(out, "{pad}}}\n").unwrap();

    writeln!(out, "{pad}impl<'a> {rust_name}<'a> {{").unwrap();
    writeln!(
        out,
        "{pad}    pub fn FromWords(words: &'a [u32]) -> Option<Self> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{pad}        Some(Self {{ view: {view_type}::new(words)? }})"
    )
    .unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    match target {
        AliasTarget::BoolArray => {
            writeln!(
                out,
                "{pad}    fn DetectLen(words: &'a [u32]) -> Option<usize> {{"
            )
            .unwrap();
            writeln!(out, "{pad}        StringView::detect_len(words)").unwrap();
            writeln!(out, "{pad}    }}").unwrap();
        }
        AliasTarget::Array => write_alias_array_detect_len(out, registry, message, indent)?,
        AliasTarget::Map => write_alias_map_detect_len(out, registry, message, indent)?,
    }
    writeln!(
        out,
        "{pad}    pub fn Detect(words: &'a [u32]) -> Option<&'a [u32]> {{"
    )
    .unwrap();
    writeln!(out, "{pad}        words.get(..Self::DetectLen(words)?)").unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    let field = &message.field[0];
    match target {
        AliasTarget::Array => {
            if let Some(return_ty) = repeated_scalar_type(field) {
                writeln!(out, "{pad}    pub fn values(self) -> {return_ty} {{").unwrap();
                writeln!(
                    out,
                    "{pad}        {}.expect(\"generated alias invariant violated: {rust_name}\")",
                    repeated_scalar_expr(field, "self.view")?
                )
                .unwrap();
                writeln!(out, "{pad}    }}").unwrap();
            } else if let Some(return_ty) = repeated_view_return(field, registry)? {
                writeln!(out, "{pad}    pub fn values(self) -> {return_ty} {{").unwrap();
                writeln!(out, "{pad}        ViewArray::new(self.view)").unwrap();
                writeln!(out, "{pad}    }}").unwrap();
            }
        }
        AliasTarget::Map => {
            let return_ty = map_view_return(field, registry)?;
            writeln!(out, "{pad}    pub fn entries(self) -> {return_ty} {{").unwrap();
            writeln!(out, "{pad}        ViewMap::new(self.view)").unwrap();
            writeln!(out, "{pad}    }}").unwrap();
        }
        AliasTarget::BoolArray => {
            writeln!(out, "{pad}    pub fn values(self) -> BoolArray<'a> {{").unwrap();
            writeln!(out, "{pad}        self.view.as_bool_array()").unwrap();
            writeln!(out, "{pad}    }}").unwrap();
        }
    }
    writeln!(out, "{pad}}}\n").unwrap();
    writeln!(out, "{pad}impl<'a> FieldDecode<'a> for {rust_name}<'a> {{").unwrap();
    writeln!(
        out,
        "{pad}    fn decode(field: FieldView<'a>) -> Option<Self> {{"
    )
    .unwrap();
    writeln!(out, "{pad}        Self::FromWords(field.object_words()?)").unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(out, "{pad}}}\n").unwrap();
    Ok(())
}

fn generate_alias_extra(
    out: &mut String,
    registry: &Context<'_, '_>,
    message: &DescriptorProto,
    full: &str,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    let field = &message.field[0];
    let mutable_name = rust_mutable_base_name(registry, full)?;
    let mutable_ty = mutable_field_type(field, registry)?;
    writeln!(out, "{pad}pub type {mutable_name}<'a> = {mutable_ty};\n").unwrap();
    Ok(())
}

fn live_fields(message: &DescriptorProto) -> BTreeMap<i32, &FieldDescriptorProto> {
    message
        .field
        .iter()
        .filter(|field| {
            !field
                .options
                .as_ref()
                .and_then(|o| o.deprecated)
                .unwrap_or(false)
        })
        .map(|field| (field.number(), field))
        .collect()
}

struct FieldNames {
    getter: String,
    constant: String,
}

fn field_names(fields: &BTreeMap<i32, &FieldDescriptorProto>) -> BTreeMap<i32, FieldNames> {
    let mut occupied: HashSet<String> = [
        "FromWords",
        "HasField",
        "Detect",
        "DetectLen",
        "New",
        "EncodeToUnit",
        "SerializeWords",
        "SerializeIntoBuffer",
        "default",
        "decode",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let mut names = BTreeMap::new();
    for (&number, field) in fields {
        let base = format!("{}_FIELD_ID", field.name().to_ascii_uppercase());
        let mut constant = base.clone();
        if !occupied.insert(constant.clone()) {
            constant = format!("{base}_{number}");
            occupied.insert(constant.clone());
        }
        names.insert(
            number,
            FieldNames {
                constant,
                getter: String::new(),
            },
        );
    }
    let original: HashSet<_> = fields.values().map(|f| f.name()).collect();
    for (number, field) in fields {
        let mut getter = rust_member_name(field.name(), original.iter().copied());
        if occupied.contains(&getter) {
            while occupied.contains(&getter) || original.contains(getter.as_str()) {
                getter.push('_');
            }
        }
        occupied.insert(getter.clone());
        names.get_mut(number).unwrap().getter = getter;
    }
    names
}

fn generate_regular_message(
    out: &mut String,
    registry: &Context<'_, '_>,
    message: &DescriptorProto,
    full: &str,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    let rust_name = registry
        .rust_types
        .get(full)
        .ok_or_else(|| format!("missing rust name for {full}"))?;

    writeln!(out, "{pad}#[derive(Clone, Copy, Debug)]").unwrap();
    writeln!(out, "{pad}pub struct {rust_name}<'a> {{").unwrap();
    writeln!(out, "{pad}    view: MessageView<'a>,").unwrap();
    writeln!(out, "{pad}}}\n").unwrap();

    writeln!(out, "{pad}impl<'a> {rust_name}<'a> {{").unwrap();
    writeln!(
        out,
        "{pad}    pub fn FromWords(words: &'a [u32]) -> Option<Self> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{pad}        Some(Self {{ view: MessageView::new(words)? }})"
    )
    .unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    write_message_detect_len(out, registry, message, indent)?;
    writeln!(
        out,
        "{pad}    pub fn Detect(words: &'a [u32]) -> Option<&'a [u32]> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{pad}        Some(words.get(..Self::DetectLen(words)?)?)"
    )
    .unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(
        out,
        "{pad}    pub fn HasField(self, id: usize) -> bool {{ self.view.has_field(id) }}"
    )
    .unwrap();
    out.push('\n');

    let fields = live_fields(message);
    let names = field_names(&fields);
    for field in fields.values() {
        writeln!(
            out,
            "{pad}    pub const {}: usize = {};",
            names[&field.number()].constant,
            field.number() - 1
        )
        .unwrap();
    }
    out.push('\n');
    for field in fields.values() {
        generate_getter(out, registry, &names[&field.number()], field, indent)?;
    }
    writeln!(out, "{pad}}}\n").unwrap();
    writeln!(out, "{pad}impl<'a> FieldDecode<'a> for {rust_name}<'a> {{").unwrap();
    writeln!(
        out,
        "{pad}    fn decode(field: FieldView<'a>) -> Option<Self> {{"
    )
    .unwrap();
    writeln!(out, "{pad}        Some(Self {{ view: field.message()? }})").unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(out, "{pad}}}\n").unwrap();
    Ok(())
}

fn generate_mutable_message(
    out: &mut String,
    registry: &Context<'_, '_>,
    message: &DescriptorProto,
    full: &str,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    let mutable_name = rust_mutable_base_name(registry, full)?;
    let readonly_name = rust_type_name(registry, full)?;

    let fields = live_fields(message);
    let names = field_names(&fields);
    let max_id = fields.keys().last().copied().unwrap_or(0);
    let accessed_words = (max_id + 63) / 64;

    writeln!(out, "{pad}#[derive(Clone, Debug, Default)]").unwrap();
    writeln!(out, "{pad}pub struct {mutable_name}<'a> {{").unwrap();
    writeln!(
        out,
        "{pad}    source_view: MutableMessage<'a, {max_id}, {accessed_words}>,"
    )
    .unwrap();
    for field in fields.values() {
        writeln!(
            out,
            "{pad}    _{}: {},",
            field.name(),
            mutable_field_type(field, registry)?
        )
        .unwrap();
    }
    writeln!(out, "{pad}}}\n").unwrap();

    writeln!(out, "{pad}impl<'a> {mutable_name}<'a> {{").unwrap();
    writeln!(out, "{pad}    pub fn New() -> Self {{ Self::default() }}").unwrap();
    writeln!(
        out,
        "{pad}    pub fn FromWords(words: &'a [u32]) -> Option<Self> {{"
    )
    .unwrap();
    writeln!(out, "{pad}        Some(Self {{ source_view: MutableMessage::from_words(words)?, ..Self::default() }})").unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(out, "{pad}    /// Reports field presence in the original source. Reload the serialized words to observe edits.").unwrap();
    writeln!(
        out,
        "{pad}    pub fn HasField(&self, id: usize) -> bool {{ self.source_view.has_field(id) }}"
    )
    .unwrap();
    writeln!(
        out,
        "{pad}    fn EncodeToUnit(&self, buffer: &mut Buffer) -> Result<Unit, MutableError> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{pad}        if let Some(words) = self.source_view.clean_words().and_then({readonly_name}::Detect) {{"
    )
    .unwrap();
    writeln!(
        out,
        "{pad}            return Ok(protocache_core::mutable::copy_words(words, buffer, false));"
    )
    .unwrap();
    writeln!(out, "{pad}        }}").unwrap();
    writeln!(out, "{pad}        let last = buffer.len();").unwrap();
    writeln!(
        out,
        "{pad}        let mut parts = [Unit::empty(); {max_id}];"
    )
    .unwrap();
    for field in fields.values().rev() {
        let field_id = &names[&field.number()].constant;
        writeln!(
            out,
            "{pad}        self.source_view.serialize_field({readonly_name}::{field_id}, &self._{}, buffer, &mut parts[{readonly_name}::{field_id}])?;",
            field.name()
        )
        .unwrap();
    }
    writeln!(out, "{pad}        serialize_message_at(&mut parts, buffer, last).ok_or_else(|| MutableError::SerializeFailed {{").unwrap();
    writeln!(out, "{pad}            descriptor: \"{full}\".to_owned(),").unwrap();
    writeln!(out, "{pad}            field: \"<message>\".to_owned(),").unwrap();
    writeln!(out, "{pad}        }})").unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(
        out,
        "{pad}    pub fn SerializeWords(&self) -> Result<Vec<u32>, MutableError> {{"
    )
    .unwrap();
    writeln!(out, "{pad}        let mut buffer = Buffer::new();").unwrap();
    writeln!(
        out,
        "{pad}        let _ = self.SerializeIntoBuffer(&mut buffer)?;"
    )
    .unwrap();
    writeln!(out, "{pad}        Ok(buffer.view().to_vec())").unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(out, "{pad}    pub fn SerializeIntoBuffer<'b>(&self, buffer: &'b mut Buffer) -> Result<&'b [u32], MutableError> {{").unwrap();
    writeln!(out, "{pad}        buffer.clear();").unwrap();
    writeln!(out, "{pad}        let _ = self.EncodeToUnit(buffer)?;").unwrap();
    writeln!(out, "{pad}        Ok(buffer.view())").unwrap();
    writeln!(out, "{pad}    }}").unwrap();

    for field in fields.values() {
        generate_mutable_getter(
            out,
            registry,
            &names[&field.number()],
            field,
            indent,
            &readonly_name,
        )?;
    }
    writeln!(out, "{pad}}}\n").unwrap();

    writeln!(
        out,
        "{pad}impl<'a> MutableField<'a> for {mutable_name}<'a> {{"
    )
    .unwrap();
    writeln!(out, "{pad}    const BORROWS_OBJECT: bool = true;").unwrap();
    writeln!(
        out,
        "{pad}    fn decode(field: FieldView<'a>) -> Option<Self> {{"
    )
    .unwrap();
    writeln!(out, "{pad}        Self::FromWords(field.object_words()?)").unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(
        out,
        "{pad}    fn detect<'b>(field: FieldView<'b>) -> Option<&'b [u32]> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{pad}        if field.is_object_offset() {{ {readonly_name}::Detect(field.object_words()?) }} else {{ field.raw_words() }}"
    )
    .unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(
        out,
        "{pad}    fn encode(&self, buffer: &mut Buffer) -> Result<Unit, MutableError> {{"
    )
    .unwrap();
    writeln!(out, "{pad}        self.EncodeToUnit(buffer)").unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    writeln!(
        out,
        "{pad}    fn is_dirty(&self) -> bool {{ self.source_view.has_any_accessed() }}"
    )
    .unwrap();
    writeln!(out, "{pad}}}\n").unwrap();

    writeln!(
        out,
        "{pad}impl<'a> MutableArrayElement<'a> for {mutable_name}<'a> {{}}\n"
    )
    .unwrap();
    Ok(())
}

fn generate_mutable_getter(
    out: &mut String,
    registry: &Context<'_, '_>,
    names: &FieldNames,
    field: &FieldDescriptorProto,
    indent: usize,
    readonly_name: &str,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    let name = &names.getter;
    let field_id = &names.constant;
    writeln!(
        out,
        "{pad}    pub fn {name}(&mut self) -> {} {{",
        mutable_getter_return_type(field, registry)?
    )
    .unwrap();
    let storage = field.name();
    let access = format!("get_field({readonly_name}::{field_id}, &mut self._{storage})");
    let suffix = if field.label() != Label::Repeated && field.r#type() == Type::Message {
        ".get_mut()"
    } else {
        ""
    };
    writeln!(out, "{pad}        self.source_view.{access}{suffix}").unwrap();
    writeln!(out, "{pad}    }}\n").unwrap();
    Ok(())
}

fn write_alias_array_detect_len(
    out: &mut String,
    registry: &Context<'_, '_>,
    message: &DescriptorProto,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    let field = &message.field[0];
    writeln!(
        out,
        "{pad}    fn DetectLen(words: &'a [u32]) -> Option<usize> {{"
    )
    .unwrap();
    match field.r#type() {
        Type::Int32
        | Type::Sint32
        | Type::Sfixed32
        | Type::Uint32
        | Type::Fixed32
        | Type::Int64
        | Type::Sint64
        | Type::Sfixed64
        | Type::Uint64
        | Type::Fixed64
        | Type::Float
        | Type::Double
        | Type::Enum => {
            writeln!(out, "{pad}        ArrayView::detect_len(words)").unwrap();
        }
        _ => {
            let detect_expr = singular_detect_expr(field, registry, "item")?;
            writeln!(
                out,
                "{pad}        Some(protocache_core::detect_array_with(words, |item| {detect_expr})?.len())"
            )
            .unwrap();
        }
    }
    writeln!(out, "{pad}    }}").unwrap();
    Ok(())
}

fn write_alias_map_detect_len(
    out: &mut String,
    registry: &Context<'_, '_>,
    message: &DescriptorProto,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    let (key, value) = map_entry_fields(&message.field[0], registry)?;
    let key_expr = singular_detect_expr(key, registry, "key")?;
    let value_expr = singular_detect_expr(value, registry, "value")?;
    writeln!(
        out,
        "{pad}    fn DetectLen(words: &'a [u32]) -> Option<usize> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{pad}        Some(protocache_core::detect_map_with(words, |key| {key_expr}, |value| {value_expr})?.len())"
    )
    .unwrap();
    writeln!(out, "{pad}    }}").unwrap();
    Ok(())
}

fn write_message_detect_len(
    out: &mut String,
    registry: &Context<'_, '_>,
    message: &DescriptorProto,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    writeln!(
        out,
        "{pad}    fn DetectLen(words: &'a [u32]) -> Option<usize> {{"
    )
    .unwrap();

    let fields = live_fields(message);

    let max_number = fields.last_key_value().expect("validated active message").0;
    writeln!(out, "{pad}        let core = MessageView::new(words)?;").unwrap();
    write!(out, "{pad}        if core.has_fields_after({max_number})").unwrap();
    for field in &message.field {
        if field.number() < *max_number && field.options.as_ref().is_some_and(|o| o.deprecated()) {
            write!(out, " || core.has_field({})", field.number() - 1).unwrap();
        }
    }
    writeln!(out, " {{ return None; }}").unwrap();
    let objects: Vec<_> = fields.values().filter(|f| field_needs_detect(f)).collect();
    if objects.is_empty() {
        writeln!(out, "{pad}        MessageView::detect_len(words)").unwrap();
    } else {
        let ids: Vec<_> = objects.iter().map(|f| f.number() - 1).collect();
        writeln!(
            out,
            "{pad}        core.detect_objects(&{ids:?}, |id, field| match id {{"
        )
        .unwrap();
        for field in objects {
            let detect = field_detect_expr(field, registry, "field")?;
            writeln!(out, "{pad}            {} => {detect},", field.number() - 1).unwrap();
        }
        writeln!(out, "{pad}            _ => unreachable!(),").unwrap();
        writeln!(out, "{pad}        }})").unwrap();
    }
    writeln!(out, "{pad}    }}").unwrap();
    Ok(())
}

fn field_detect_expr(
    field: &FieldDescriptorProto,
    registry: &Context<'_, '_>,
    var: &str,
) -> Result<String, String> {
    if is_map_field(field, registry) {
        let (key, value) = map_entry_fields(field, registry)?;
        let key_expr = singular_detect_expr(key, registry, "key")?;
        let value_expr = singular_detect_expr(value, registry, "value")?;
        return Ok(format!(
            "protocache_core::detect_map_with({var}.object_words()?, |key| {key_expr}, |value| {value_expr})"
        ));
    }

    if field.label() == Label::Repeated {
        return Ok(match field.r#type() {
            Type::Bool => format!("{var}.detect_string()"),
            Type::Int32
            | Type::Sint32
            | Type::Sfixed32
            | Type::Uint32
            | Type::Fixed32
            | Type::Int64
            | Type::Sint64
            | Type::Sfixed64
            | Type::Uint64
            | Type::Fixed64
            | Type::Float
            | Type::Double
            | Type::Enum => format!("{var}.detect_array()"),
            _ => {
                let item_expr = singular_detect_expr(field, registry, "item")?;
                format!(
                    "protocache_core::detect_array_with({var}.object_words()?, |item| {item_expr})"
                )
            }
        });
    }

    singular_detect_expr(field, registry, var)
}

fn field_needs_detect(field: &FieldDescriptorProto) -> bool {
    field.label() == Label::Repeated
        || matches!(field.r#type(), Type::Message | Type::String | Type::Bytes)
}

fn singular_detect_expr(
    field: &FieldDescriptorProto,
    registry: &Context<'_, '_>,
    var: &str,
) -> Result<String, String> {
    Ok(match field.r#type() {
        Type::Bool
        | Type::Int32
        | Type::Sint32
        | Type::Sfixed32
        | Type::Uint32
        | Type::Fixed32
        | Type::Int64
        | Type::Sint64
        | Type::Sfixed64
        | Type::Uint64
        | Type::Fixed64
        | Type::Float
        | Type::Double
        | Type::Enum => format!("{var}.detect_scalar()"),
        Type::String | Type::Bytes => format!("{var}.detect_string()"),
        Type::Message => {
            let rust_type = rust_type_name(registry, field.type_name())?;
            format!(
                "if {var}.is_object_offset() {{ {rust_type}::Detect({var}.object_words()?) }} else {{ {var}.raw_words() }}"
            )
        }
        other => return Err(format!("unsupported detect type: {other:?}")),
    })
}

fn mutable_field_type(
    field: &FieldDescriptorProto,
    registry: &Context<'_, '_>,
) -> Result<String, String> {
    if is_map_field(field, registry) {
        let (key, value) = map_entry_fields(field, registry)?;
        return Ok(format!(
            "MutableMap<'a, {}, {}>",
            mutable_key_type(key)?,
            mutable_value_type(value, registry)?,
        ));
    }

    if field.label() == Label::Repeated {
        return Ok(format!(
            "MutableArray<'a, {}>",
            mutable_value_type(field, registry)?
        ));
    }

    if field.r#type() == Type::Message {
        return Ok(format!(
            "LazyMessage<{}>",
            mutable_value_type(field, registry)?
        ));
    }

    mutable_value_type(field, registry)
}

fn mutable_getter_return_type(
    field: &FieldDescriptorProto,
    registry: &Context<'_, '_>,
) -> Result<String, String> {
    if field.label() != Label::Repeated && field.r#type() == Type::Message {
        return Ok(format!("&mut {}", mutable_value_type(field, registry)?));
    }
    Ok(format!("&mut {}", mutable_field_type(field, registry)?))
}

fn mutable_key_type(field: &FieldDescriptorProto) -> Result<String, String> {
    Ok(match field.r#type() {
        Type::String => "String".to_owned(),
        Type::Int32 | Type::Sint32 | Type::Sfixed32 => "i32".to_owned(),
        Type::Uint32 | Type::Fixed32 => "u32".to_owned(),
        Type::Int64 | Type::Sint64 | Type::Sfixed64 => "i64".to_owned(),
        Type::Uint64 | Type::Fixed64 => "u64".to_owned(),
        other => return Err(format!("unsupported mutable map key type: {other:?}")),
    })
}

fn mutable_value_type(
    field: &FieldDescriptorProto,
    registry: &Context<'_, '_>,
) -> Result<String, String> {
    if let Some(ty) = scalar_type(field.r#type()) {
        return Ok(ty.to_owned());
    }
    Ok(match field.r#type() {
        Type::String => "String".to_owned(),
        Type::Bytes => "Vec<u8>".to_owned(),
        Type::Message => format!(
            "{}<'a>",
            rust_mutable_base_name(registry, field.type_name())?
        ),
        other => return Err(format!("unsupported mutable value type: {other:?}")),
    })
}

fn generate_getter(
    out: &mut String,
    registry: &Context<'_, '_>,
    names: &FieldNames,
    field: &FieldDescriptorProto,
    indent: usize,
) -> Result<(), String> {
    let pad = "    ".repeat(indent);
    let name = &names.getter;
    let field_id = &names.constant;

    if is_map_field(field, registry) {
        let return_ty = map_view_return(field, registry)?;
        writeln!(
            out,
            "{pad}    pub fn {name}(self) -> Option<{return_ty}> {{"
        )
        .unwrap();
        writeln!(
            out,
            "{pad}        Some(ViewMap::new(self.view.map(Self::{field_id})?))"
        )
        .unwrap();
        writeln!(out, "{pad}    }}\n").unwrap();
        return Ok(());
    }

    if field.label() == Label::Repeated {
        if let Some(return_ty) = repeated_scalar_type(field) {
            writeln!(
                out,
                "{pad}    pub fn {name}(self) -> Option<{return_ty}> {{"
            )
            .unwrap();
            let expr = if field.r#type() == Type::Bool {
                format!("self.view.bools(Self::{field_id})")
            } else {
                repeated_scalar_expr(field, &format!("self.view.array(Self::{field_id})?"))?
            };
            writeln!(out, "{pad}        {expr}").unwrap();
            writeln!(out, "{pad}    }}\n").unwrap();
            return Ok(());
        }

        if let Some(return_ty) = repeated_view_return(field, registry)? {
            writeln!(
                out,
                "{pad}    pub fn {name}(self) -> Option<{return_ty}> {{"
            )
            .unwrap();
            writeln!(
                out,
                "{pad}        Some(ViewArray::new(self.view.array(Self::{field_id})?))"
            )
            .unwrap();
            writeln!(out, "{pad}    }}\n").unwrap();
            return Ok(());
        }

        writeln!(
            out,
            "{pad}    pub fn {name}(self) -> Option<ArrayView<'a>> {{"
        )
        .unwrap();
        writeln!(out, "{pad}        self.view.array(Self::{field_id})").unwrap();
        writeln!(out, "{pad}    }}\n").unwrap();
        return Ok(());
    }

    match field.r#type() {
        Type::String => {
            writeln!(out, "{pad}    pub fn {name}(self) -> Option<&'a str> {{").unwrap();
            writeln!(
                out,
                "{pad}        self.view.string(Self::{field_id})?.as_str()"
            )
            .unwrap();
        }
        Type::Bytes => {
            writeln!(out, "{pad}    pub fn {name}(self) -> Option<&'a [u8]> {{").unwrap();
            writeln!(out, "{pad}        self.view.bytes(Self::{field_id})").unwrap();
        }
        ty if scalar_type(ty).is_some() => {
            let ty = scalar_type(ty).unwrap();
            writeln!(out, "{pad}    pub fn {name}(self) -> {ty} {{").unwrap();
            writeln!(
                out,
                "{pad}        self.view.scalar::<{ty}>(Self::{field_id}).unwrap_or_default()"
            )
            .unwrap();
        }
        Type::Message => {
            let rust_type = rust_type_name(registry, field.type_name())?;
            writeln!(
                out,
                "{pad}    pub fn {name}(self) -> Option<{rust_type}<'a>> {{"
            )
            .unwrap();
            writeln!(
                out,
                "{pad}        {rust_type}::decode(self.view.field(Self::{field_id})?)"
            )
            .unwrap();
        }
        other => {
            return Err(format!(
                "unsupported field type {other:?} for {}",
                field.name()
            ));
        }
    }
    writeln!(out, "{pad}    }}\n").unwrap();
    Ok(())
}

fn scalar_type(ty: Type) -> Option<&'static str> {
    Some(match ty {
        Type::Bool => "bool",
        Type::Int32 | Type::Sint32 | Type::Sfixed32 => "i32",
        Type::Uint32 | Type::Fixed32 => "u32",
        Type::Int64 | Type::Sint64 | Type::Sfixed64 => "i64",
        Type::Uint64 | Type::Fixed64 => "u64",
        Type::Float => "f32",
        Type::Double => "f64",
        Type::Enum => "EnumValue",
        _ => return None,
    })
}

fn repeated_scalar_type(field: &FieldDescriptorProto) -> Option<String> {
    if field.label() != Label::Repeated {
        return None;
    }
    if field.r#type() == Type::Bool {
        Some("BoolArray<'a>".to_owned())
    } else {
        Some(format!("ScalarArray<'a, {}>", scalar_type(field.r#type())?))
    }
}

fn repeated_scalar_expr(field: &FieldDescriptorProto, array_expr: &str) -> Result<String, String> {
    let ty = scalar_type(field.r#type())
        .ok_or_else(|| format!("unsupported repeated scalar type: {:?}", field.r#type()))?;
    Ok(format!("{array_expr}.scalars::<{ty}>()"))
}

fn repeated_view_return(
    field: &FieldDescriptorProto,
    registry: &Context<'_, '_>,
) -> Result<Option<String>, String> {
    Ok(match field.r#type() {
        Type::String | Type::Bytes => Some("ViewArray<'a, StringView<'a>>".to_owned()),
        Type::Message => {
            if is_map_field(field, registry) {
                None
            } else {
                let rust_type = rust_type_name(registry, field.type_name())?;
                Some(format!("ViewArray<'a, {rust_type}<'a>>"))
            }
        }
        _ => None,
    })
}

fn map_entry_fields<'a>(
    field: &FieldDescriptorProto,
    registry: &'a Context<'_, '_>,
) -> Result<(&'a FieldDescriptorProto, &'a FieldDescriptorProto), String> {
    let entry = registry
        .map_entries
        .get(field.type_name())
        .ok_or_else(|| format!("missing map entry for {}", field.type_name()))?;
    match entry.field.as_slice() {
        [key, value] => Ok((key, value)),
        _ => Err(format!("invalid map entry for {}", field.type_name())),
    }
}

fn map_view_return(
    field: &FieldDescriptorProto,
    registry: &Context<'_, '_>,
) -> Result<String, String> {
    let (key, value) = map_entry_fields(field, registry)?;
    Ok(format!(
        "ViewMap<'a, {}, {}>",
        decode_type_name(key, registry)?,
        decode_type_name(value, registry)?
    ))
}

fn decode_type_name(
    field: &FieldDescriptorProto,
    registry: &Context<'_, '_>,
) -> Result<String, String> {
    if let Some(ty) = scalar_type(field.r#type()) {
        return Ok(ty.to_owned());
    }
    Ok(match field.r#type() {
        Type::String | Type::Bytes => "StringView<'a>".to_owned(),
        Type::Message => {
            let rust_type = rust_type_name(registry, field.type_name())?;
            format!("{rust_type}<'a>")
        }
        other => return Err(format!("unsupported decode type: {other:?}")),
    })
}

fn rust_type_name(registry: &Context<'_, '_>, full_name: &str) -> Result<String, String> {
    let name = registry
        .rust_types
        .get(full_name)
        .ok_or_else(|| format!("unknown type {full_name}"))?;
    let package = &registry.packages[full_name];
    if registry.kind == OutputKind::Readonly && package == registry.package {
        return Ok(name.clone());
    }
    let mut path = if registry.kind == OutputKind::Extra {
        String::from("super::")
    } else if registry.package.is_empty() {
        String::from("self::")
    } else {
        "super::".repeat(package_depth(registry.package))
    };
    if !package.is_empty() {
        path.push_str(&registry.module_path(package).join("::"));
        path.push_str("::");
    }
    path.push_str(name);
    Ok(path)
}

fn rust_mutable_base_name(registry: &Context<'_, '_>, full_name: &str) -> Result<String, String> {
    let name = registry
        .mutable_names
        .get(full_name)
        .ok_or_else(|| format!("unknown mutable type {full_name}"))?;
    if registry.source_files[full_name] == registry.file {
        Ok(name.clone())
    } else {
        Ok(format!("super::{name}"))
    }
}

fn flatten_name(full_name: &str, package: &str, is_alias: bool, has_parent: bool) -> String {
    let skip = if package.is_empty() {
        0
    } else {
        package.trim_start_matches('.').split('.').count()
    };
    let parts = full_name
        .trim_start_matches('.')
        .split('.')
        .skip(skip)
        .collect::<Vec<_>>();
    if is_alias && has_parent {
        parts.last().copied().unwrap_or_default().to_owned()
    } else {
        parts.join("")
    }
}

fn package_prefix(package: &str) -> String {
    if package.is_empty() {
        String::new()
    } else {
        format!(".{package}")
    }
}

fn package_depth(package: &str) -> usize {
    if package.is_empty() {
        0
    } else {
        package.split('.').count()
    }
}

fn is_map_field(field: &FieldDescriptorProto, registry: &Context<'_, '_>) -> bool {
    field.label() == Label::Repeated
        && field.r#type() == Type::Message
        && registry.map_entries.contains_key(field.type_name())
}

#[cfg(test)]
mod tests {
    use super::*;

    use prost_types::{EnumValueDescriptorProto, FieldOptions, MessageOptions};

    #[test]
    fn generates_readonly_and_extra_for_representative_schema() {
        let request = CodeGeneratorRequest {
            file_to_generate: vec!["schemas/complex.proto".to_owned()],
            parameter: Some("extra".to_owned()),
            proto_file: vec![representative_file()],
            compiler_version: None,
        };

        let response = generate_response(&request).unwrap();
        assert_eq!(response.file.len(), 2);
        assert_eq!(response.file[0].name(), "schemas/complex.pc.rs");
        assert_eq!(response.file[1].name(), "schemas/complex.pc-ex.rs");

        let readonly = response.file[0].content();
        for expected in [
            "pub mod demo {",
            "pub mod nested {",
            "pub enum Mode",
            "pub struct Child<'a>",
            "pub struct Root<'a>",
            "pub struct RootInner<'a>",
            "pub struct Floats<'a>",
            "pub struct Bools<'a>",
            "view: StringView<'a>",
            "StringView::detect_len(words)",
            "pub fn values(self) -> BoolArray<'a>",
            "pub struct AliasMap<'a>",
            "pub fn parent(self) -> Option<Root<'a>>",
            "pub fn labels(self) -> Option<ViewMap<'a, StringView<'a>, Child<'a>>>",
        ] {
            assert!(
                readonly.contains(expected),
                "missing readonly fragment: {expected}"
            );
        }
        assert!(!readonly.contains("OBSOLETE_FIELD_ID"));
        assert!(!readonly.contains("fn obsolete("));

        let extra = response.file[1].content();
        for expected in [
            "pub struct ChildMutable<'a>",
            "pub struct RootMutable<'a>",
            "pub struct RootInnerMutable<'a>",
            "pub type FloatsMutable<'a> = MutableArray<'a, f32>;",
            "pub type BoolsMutable<'a> = MutableArray<'a, bool>;",
            "pub type AliasMapMutable<'a> = MutableMap<'a, String, ChildMutable<'a>>;",
            "_labels: MutableMap<'a, String, ChildMutable<'a>>",
        ] {
            assert!(
                extra.contains(expected),
                "missing extra fragment: {expected}"
            );
        }
        assert!(!extra.contains("_obsolete:"));
        assert!(!extra.contains("fn obsolete("));
    }

    #[test]
    fn emits_only_requested_files_and_readonly_without_extra_parameter() {
        let dependency = FileDescriptorProto {
            name: Some("dependency.proto".to_owned()),
            syntax: Some("proto3".into()),
            message_type: vec![DescriptorProto {
                name: Some("Dependency".to_owned()),
                field: vec![field("value", 1, Label::Optional, Type::Int32, None)],
                ..DescriptorProto::default()
            }],
            ..FileDescriptorProto::default()
        };
        let request = CodeGeneratorRequest {
            file_to_generate: vec!["dependency.proto".to_owned()],
            parameter: None,
            proto_file: vec![representative_file(), dependency],
            compiler_version: None,
        };

        let response = generate_response(&request).unwrap();
        assert_eq!(response.file.len(), 1);
        assert_eq!(response.file[0].name(), "dependency.pc.rs");
        assert!(
            response.file[0]
                .content()
                .contains("pub struct Dependency<'a>")
        );
    }

    #[test]
    fn rejects_alias_with_deprecated_sibling_before_generation() {
        let mut old = field("old", 2, Label::Optional, Type::Int32, None);
        old.options = Some(FieldOptions {
            deprecated: Some(true),
            ..Default::default()
        });
        let request = CodeGeneratorRequest {
            file_to_generate: vec!["invalid.proto".to_owned()],
            proto_file: vec![FileDescriptorProto {
                name: Some("invalid.proto".to_owned()),
                syntax: Some("proto3".into()),
                message_type: vec![DescriptorProto {
                    name: Some("Alias".to_owned()),
                    field: vec![field("_", 1, Label::Repeated, Type::Int32, None), old],
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        assert!(
            generate_response(&request)
                .unwrap_err()
                .contains("InvalidAlias")
        );
    }

    #[test]
    fn rejects_invalid_schema_before_generation() {
        let request = CodeGeneratorRequest {
            file_to_generate: vec!["invalid.proto".to_owned()],
            parameter: Some("extra".to_owned()),
            proto_file: vec![FileDescriptorProto {
                name: Some("invalid.proto".to_owned()),
                syntax: Some("proto3".into()),
                message_type: vec![DescriptorProto {
                    name: Some("Empty".to_owned()),
                    ..DescriptorProto::default()
                }],
                ..FileDescriptorProto::default()
            }],
            compiler_version: None,
        };

        let error = generate_response(&request).unwrap_err();
        assert!(error.contains("schema validation failed"));
        assert!(error.contains("EmptyMessage"));
    }

    #[test]
    fn converts_proto_filenames() {
        assert_eq!(convert_filename("dir/item.proto"), "dir/item.pc.rs");
        assert_eq!(convert_ex_filename("dir/item.proto"), "dir/item.pc-ex.rs");
        assert_eq!(convert_filename("schema"), "schema.pc.rs");
    }

    fn representative_file() -> FileDescriptorProto {
        let child = DescriptorProto {
            name: Some("Child".to_owned()),
            field: vec![
                field("name", 1, Label::Optional, Type::String, None),
                field(
                    "parent",
                    2,
                    Label::Optional,
                    Type::Message,
                    Some(".demo.nested.Root"),
                ),
            ],
            ..DescriptorProto::default()
        };
        let floats = DescriptorProto {
            name: Some("Floats".to_owned()),
            field: vec![field("_", 1, Label::Repeated, Type::Float, None)],
            ..DescriptorProto::default()
        };
        let bools = DescriptorProto {
            name: Some("Bools".to_owned()),
            field: vec![field("_", 1, Label::Repeated, Type::Bool, None)],
            ..DescriptorProto::default()
        };
        let alias_map = DescriptorProto {
            name: Some("AliasMap".to_owned()),
            nested_type: vec![map_entry(
                "EntriesEntry",
                Type::String,
                None,
                Type::Message,
                Some(".demo.nested.Child"),
            )],
            field: vec![field(
                "_",
                1,
                Label::Repeated,
                Type::Message,
                Some(".demo.nested.AliasMap.EntriesEntry"),
            )],
            ..DescriptorProto::default()
        };
        let mut obsolete = field("obsolete", 9, Label::Optional, Type::Int32, None);
        obsolete.options = Some(FieldOptions {
            deprecated: Some(true),
            ..FieldOptions::default()
        });
        let root = DescriptorProto {
            name: Some("Root".to_owned()),
            nested_type: vec![
                map_entry(
                    "LabelsEntry",
                    Type::String,
                    None,
                    Type::Message,
                    Some(".demo.nested.Child"),
                ),
                DescriptorProto {
                    name: Some("Inner".to_owned()),
                    field: vec![field("enabled", 1, Label::Optional, Type::Bool, None)],
                    ..DescriptorProto::default()
                },
            ],
            field: vec![
                field("id", 1, Label::Optional, Type::Int32, None),
                field("title", 2, Label::Optional, Type::String, None),
                field("payload", 3, Label::Optional, Type::Bytes, None),
                field(
                    "mode",
                    4,
                    Label::Optional,
                    Type::Enum,
                    Some(".demo.nested.Mode"),
                ),
                field(
                    "child",
                    5,
                    Label::Optional,
                    Type::Message,
                    Some(".demo.nested.Child"),
                ),
                field("values", 6, Label::Repeated, Type::Uint64, None),
                field(
                    "labels",
                    7,
                    Label::Repeated,
                    Type::Message,
                    Some(".demo.nested.Root.LabelsEntry"),
                ),
                field(
                    "floats",
                    8,
                    Label::Optional,
                    Type::Message,
                    Some(".demo.nested.Floats"),
                ),
                obsolete,
                field(
                    "inner",
                    10,
                    Label::Optional,
                    Type::Message,
                    Some(".demo.nested.Root.Inner"),
                ),
                field(
                    "alias_map",
                    11,
                    Label::Optional,
                    Type::Message,
                    Some(".demo.nested.AliasMap"),
                ),
            ],
            ..DescriptorProto::default()
        };

        FileDescriptorProto {
            name: Some("schemas/complex.proto".to_owned()),
            syntax: Some("proto3".into()),
            package: Some("demo.nested".to_owned()),
            enum_type: vec![EnumDescriptorProto {
                name: Some("Mode".to_owned()),
                value: vec![
                    enum_value("MODE_UNSPECIFIED", 0),
                    enum_value("MODE_ACTIVE", 1),
                ],
                ..EnumDescriptorProto::default()
            }],
            message_type: vec![child, floats, bools, alias_map, root],
            ..FileDescriptorProto::default()
        }
    }

    fn enum_value(name: &str, number: i32) -> EnumValueDescriptorProto {
        EnumValueDescriptorProto {
            name: Some(name.to_owned()),
            number: Some(number),
            ..EnumValueDescriptorProto::default()
        }
    }

    fn map_entry(
        name: &str,
        key_type: Type,
        key_type_name: Option<&str>,
        value_type: Type,
        value_type_name: Option<&str>,
    ) -> DescriptorProto {
        DescriptorProto {
            name: Some(name.to_owned()),
            field: vec![
                field("key", 1, Label::Optional, key_type, key_type_name),
                field("value", 2, Label::Optional, value_type, value_type_name),
            ],
            options: Some(MessageOptions {
                map_entry: Some(true),
                ..MessageOptions::default()
            }),
            ..DescriptorProto::default()
        }
    }

    fn field(
        name: &str,
        number: i32,
        label: Label,
        ty: Type,
        type_name: Option<&str>,
    ) -> FieldDescriptorProto {
        FieldDescriptorProto {
            name: Some(name.to_owned()),
            number: Some(number),
            label: Some(label as i32),
            r#type: Some(ty as i32),
            type_name: type_name.map(str::to_owned),
            ..FieldDescriptorProto::default()
        }
    }
}
