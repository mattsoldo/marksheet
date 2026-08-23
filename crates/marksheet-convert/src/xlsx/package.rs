#![allow(clippy::too_many_lines)] // ZIP inventory validation is deliberately one atomic pass.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Cursor, Read},
    path::Component,
};

use quick_xml::{
    NsReader, Reader, XmlVersion,
    events::{BytesDecl, BytesStart, Event},
    name::ResolveResult,
};
use zip::{CompressionMethod, ZipArchive};

use crate::{ConversionLimits, ConvertError, ConvertErrorCode};

use super::xml::{invalid, local_name, required_attribute, resource, validate_xml};

const OPC_RELATIONSHIPS_NS: &[u8] = b"http://schemas.openxmlformats.org/package/2006/relationships";

#[derive(Clone, Debug)]
pub(super) struct Package {
    parts: BTreeMap<String, Vec<u8>>,
    hardened: BTreeSet<String>,
    workbook_part: String,
    macro_enabled: bool,
}

impl Package {
    pub(super) fn open(bytes: &[u8], limits: ConversionLimits) -> Result<Self, ConvertError> {
        limits.check_input(bytes.len())?;
        let cursor = Cursor::new(bytes);
        let mut archive = ZipArchive::new(cursor).map_err(|error| {
            ConvertError::new(
                ConvertErrorCode::InvalidPackage,
                format!("input is not a readable ZIP package: {error}"),
            )
        })?;
        if archive.len() > limits.max_zip_entries {
            return Err(resource(
                "[zip]",
                "ZIP entry count exceeds the configured limit",
            ));
        }

        let mut parts = BTreeMap::new();
        let mut folded_names = BTreeSet::new();
        let mut total = 0_u64;
        for index in 0..archive.len() {
            let mut file = archive.by_index(index).map_err(|error| {
                ConvertError::new(
                    ConvertErrorCode::InvalidPackage,
                    format!("cannot read ZIP directory entry {index}: {error}"),
                )
            })?;
            if file.encrypted() {
                return Err(ConvertError::new(
                    ConvertErrorCode::UnsupportedPackage,
                    "encrypted XLSX entries are not accepted",
                ));
            }
            if file.is_symlink() {
                return Err(invalid(file.name(), "symlink ZIP entries are not accepted"));
            }
            if !matches!(
                file.compression(),
                CompressionMethod::Stored | CompressionMethod::Deflated
            ) {
                return Err(ConvertError::new(
                    ConvertErrorCode::UnsupportedPackage,
                    format!("unsupported ZIP compression for {}", file.name()),
                ));
            }
            let raw_name = std::str::from_utf8(file.name_raw())
                .map_err(|_| {
                    ConvertError::new(
                        ConvertErrorCode::InvalidPackage,
                        "ZIP entry name is not valid UTF-8",
                    )
                })?
                .to_owned();
            // Budgets are charged against every record, including directory
            // entries: a "directory" can still declare a payload, and skipping
            // it before this point would smuggle an unbounded one past the
            // size, total-size and compression-ratio limits.
            if file.size() > limits.max_zip_entry_uncompressed_bytes {
                return Err(resource(
                    &raw_name,
                    "ZIP entry exceeds the uncompressed entry limit",
                ));
            }
            total = total
                .checked_add(file.size())
                .ok_or_else(|| resource(&raw_name, "ZIP uncompressed size overflow"))?;
            if total > limits.max_zip_total_uncompressed_bytes {
                return Err(resource(
                    &raw_name,
                    "ZIP total uncompressed size exceeds the limit",
                ));
            }
            if file.compressed_size() > 0
                && file.size()
                    > file
                        .compressed_size()
                        .saturating_mul(limits.max_zip_compression_ratio)
            {
                return Err(resource(
                    &raw_name,
                    "ZIP entry compression ratio exceeds the configured limit",
                ));
            }
            // Explicit directory entries are ordinary, valid ZIP records that
            // many writers emit (Java's, and therefore Apache POI's, among
            // them). They carry no part content and their names are not part
            // names, so they are skipped once charged above.
            if file.is_dir() {
                continue;
            }
            validate_part_name(&raw_name)?;
            if file.enclosed_name().is_none() {
                return Err(invalid(&raw_name, "ZIP entry name is not safely enclosed"));
            }
            if !folded_names.insert(raw_name.to_ascii_lowercase()) {
                return Err(invalid(&raw_name, "duplicate or case-alias ZIP entry name"));
            }
            let declared_size = file.size();
            let capacity = usize::try_from(declared_size)
                .map_err(|_| resource(&raw_name, "ZIP entry does not fit addressable memory"))?;
            let mut content = Vec::with_capacity(capacity);
            file.by_ref()
                .take(declared_size.saturating_add(1))
                .read_to_end(&mut content)
                .map_err(|error| {
                    invalid(&raw_name, &format!("cannot decompress ZIP entry: {error}"))
                })?;
            if u64::try_from(content.len()).unwrap_or(u64::MAX) != declared_size {
                return Err(invalid(
                    &raw_name,
                    "ZIP entry size does not match its directory metadata",
                ));
            }
            if parts.insert(raw_name.clone(), content).is_some() {
                return Err(invalid(&raw_name, "duplicate ZIP entry name"));
            }
        }

        let mut hardened = BTreeSet::new();
        for (name, content) in &parts {
            if has_xml_part_name(name) {
                // OOXML allows a part to be UTF-16, and Office writes custom-XML
                // and metadata parts that way. Only the parts this converter
                // actually reads have to be UTF-8; validating an auxiliary part
                // it never opens must not fail an otherwise sound package. The
                // ZIP-level size and ratio budgets still bound those bytes.
                if !is_consumed_part(name) && starts_with_utf16_bom(content) {
                    continue;
                }
                validate_xml(name, content, limits)?;
                hardened.insert(name.clone());
            }
        }
        for required in ["[Content_Types].xml", "_rels/.rels"] {
            if !parts.contains_key(required) {
                return Err(invalid(required, "required OOXML part is missing"));
            }
        }

        let mut package = Self {
            parts,
            hardened,
            workbook_part: String::new(),
            macro_enabled: false,
        };
        let content_types = ContentTypes::parse(package.part("[Content_Types].xml")?, limits)?;
        let root = package.required_relationships("_rels/.rels", "", limits)?;
        let mut office_documents = root.iter().filter(|relationship| {
            relationship.recognized_kind() == Some(RelationshipKind::OfficeDocument)
        });
        let office = office_documents
            .next()
            .ok_or_else(|| invalid("_rels/.rels", "root officeDocument relationship is missing"))?;
        if office_documents.next().is_some() {
            return Err(invalid(
                "_rels/.rels",
                "root contains multiple officeDocument relationships",
            ));
        }
        content_types.validate_relationship(office, "_rels/.rels")?;
        package.part(&office.target)?;
        package.workbook_part.clone_from(&office.target);
        package.macro_enabled =
            content_types
                .content_type(&office.target)
                .is_some_and(|content_type| {
                    content_type.eq_ignore_ascii_case(
                        "application/vnd.ms-excel.sheet.macroEnabled.main+xml",
                    ) || content_type.eq_ignore_ascii_case(
                        "application/vnd.ms-excel.template.macroEnabled.main+xml",
                    )
                });

        let mut total_relationships = 0_usize;
        for rels_part in package.parts.keys().filter(|name| {
            name.as_str() == "_rels/.rels"
                || std::path::Path::new(name)
                    .extension()
                    .is_some_and(|value| value.eq_ignore_ascii_case("rels"))
        }) {
            let source_part = package.relationship_source_part(rels_part)?;
            let relationships = package.relationships(rels_part, &source_part, limits)?;
            total_relationships = total_relationships
                .checked_add(relationships.len())
                .ok_or_else(|| resource(rels_part, "package relationship count overflow"))?;
            if total_relationships > limits.max_relationships {
                return Err(resource(
                    rels_part,
                    "package relationship count exceeds the configured limit",
                ));
            }
            for relationship in relationships {
                content_types.validate_relationship(&relationship, rels_part)?;
            }
        }
        Ok(package)
    }

    pub(super) fn workbook_part(&self) -> &str {
        &self.workbook_part
    }

    /// Returns the relationship part for `source_part` using the spelling of
    /// the physical ZIP entry when it exists. OPC part names compare
    /// case-insensitively, while fidelity reporting inventories the actual ZIP
    /// names, so callers must retain this resolved spelling as consumed.
    pub(super) fn relationship_part_name(&self, source_part: &str) -> String {
        let logical_name = relationships_part(source_part);
        self.resolve_part_name(&logical_name)
            .unwrap_or(logical_name)
    }

    pub(super) fn part(&self, name: &str) -> Result<&[u8], ConvertError> {
        self.resolve_part_name(name)
            .and_then(|actual| self.parts.get(&actual))
            .map(Vec::as_slice)
            .ok_or_else(|| invalid(name, "referenced OOXML part is missing"))
    }

    /// Resolves a part name the way OPC compares them: exactly where possible,
    /// otherwise ASCII case-insensitively. Writers do disagree on case —
    /// excelize stores `xl/SharedStrings.xml` and then points a relationship at
    /// `sharedStrings.xml` — and an exact-only lookup would reject the package.
    /// Case-aliased entries are already refused when the archive is read, so at
    /// most one part can match.
    fn resolve_part_name(&self, name: &str) -> Option<String> {
        if self.parts.contains_key(name) {
            return Some(name.to_owned());
        }
        self.parts
            .keys()
            .find(|candidate| candidate.eq_ignore_ascii_case(name))
            .cloned()
    }

    /// Returns a part that is about to be parsed as XML, hardening it first.
    ///
    /// Parts are selected by relationship target rather than by name, so a
    /// worksheet, styles, sharedStrings, or table part may carry any name the
    /// package author chooses. The name-based pass in [`Package::open`] would
    /// skip such a part entirely, so hardening runs again here, at the point
    /// the part is claimed for parsing, for anything `open` did not cover.
    /// The hardened set stores names as the archive spells them, so the claim
    /// name is resolved the same way `part` resolves it before the check.
    pub(super) fn xml_part(
        &self,
        name: &str,
        limits: ConversionLimits,
    ) -> Result<&[u8], ConvertError> {
        let content = self.part(name)?;
        if !self
            .resolve_part_name(name)
            .is_some_and(|actual| self.hardened.contains(&actual))
        {
            validate_xml(name, content, limits)?;
        }
        Ok(content)
    }

    pub(super) fn names(&self) -> impl Iterator<Item = &str> {
        self.parts.keys().map(String::as_str)
    }

    pub(super) const fn is_macro_enabled(&self) -> bool {
        self.macro_enabled
    }

    pub(super) fn relationship_inventory(
        &self,
        limits: ConversionLimits,
    ) -> Result<Vec<RelationshipInventory>, ConvertError> {
        let mut inventory = Vec::new();
        for rels_part in self.parts.keys().filter(|name| {
            name.as_str() == "_rels/.rels"
                || std::path::Path::new(name)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("rels"))
        }) {
            let source = self.relationship_source_part(rels_part)?;
            for relationship in self.relationships(rels_part, &source, limits)? {
                if inventory.len() >= limits.max_relationships {
                    return Err(resource(
                        rels_part,
                        "package relationship count exceeds the configured limit",
                    ));
                }
                inventory.push(RelationshipInventory {
                    rels_part: rels_part.clone(),
                    source: source.clone(),
                    relationship,
                });
            }
        }
        Ok(inventory)
    }

    fn relationship_source_part(&self, rels_part: &str) -> Result<String, ConvertError> {
        let logical_name = source_part_for_relationships(rels_part)?;
        Ok(self
            .resolve_part_name(&logical_name)
            .unwrap_or(logical_name))
    }

    pub(super) fn relationships(
        &self,
        rels_part: &str,
        source_part: &str,
        limits: ConversionLimits,
    ) -> Result<Vec<Relationship>, ConvertError> {
        self.parse_relationships(
            rels_part,
            source_part,
            limits,
            !is_consumed_part(source_part)
                && !source_part.eq_ignore_ascii_case(&self.workbook_part),
        )
    }

    /// Reads relationships belonging to a part the importer will consume.
    /// Missing required attributes are fatal, as are missing target parts for
    /// relationship kinds the importer follows, regardless of where the package
    /// author placed the source part. Unconsumed kinds such as `calcChain` may
    /// still point at absent regenerable content.
    pub(super) fn required_relationships(
        &self,
        rels_part: &str,
        source_part: &str,
        limits: ConversionLimits,
    ) -> Result<Vec<Relationship>, ConvertError> {
        self.parse_relationships(rels_part, source_part, limits, false)
    }

    fn parse_relationships(
        &self,
        rels_part: &str,
        source_part: &str,
        limits: ConversionLimits,
        tolerate_malformed: bool,
    ) -> Result<Vec<Relationship>, ConvertError> {
        let bytes = self.xml_part(rels_part, limits)?;
        validate_relationship_hierarchy(bytes, rels_part)?;
        let mut reader = NsReader::from_reader(bytes);
        let mut relationships = Vec::new();
        loop {
            match reader.read_event() {
                Ok(Event::Start(element) | Event::Empty(element)) => {
                    let (namespace, element_local) =
                        reader.resolver().resolve_element(element.name());
                    if element_local.as_ref() != b"Relationship" {
                        continue;
                    }
                    if !matches!(
                        namespace,
                        ResolveResult::Bound(namespace) if namespace.0 == OPC_RELATIONSHIPS_NS
                    ) {
                        return Err(invalid(
                            rels_part,
                            "Relationship element is not in the OPC relationships namespace",
                        ));
                    }
                    if relationships.len() >= limits.max_relationships {
                        return Err(resource(rels_part, "relationship count exceeds the limit"));
                    }
                    let external =
                        relationship_attribute(&reader, &element, b"TargetMode", rels_part)?
                            .is_some_and(|mode| mode.eq_ignore_ascii_case("external"));
                    // OPC requires Id and Target, but writers emit relationships
                    // missing them -- Google Sheets ships a pivot-cache
                    // relationship carrying only Type and TargetMode. When the
                    // owning part is one this converter never opens, the entry
                    // is skipped instead of failing the package; a malformed
                    // relationship on a part we do read is still an error.
                    let Some(id) = relationship_attribute(&reader, &element, b"Id", rels_part)?
                    else {
                        if tolerate_malformed {
                            continue;
                        }
                        return Err(invalid(
                            rels_part,
                            "element Relationship is missing attribute Id",
                        ));
                    };
                    if relationships
                        .iter()
                        .any(|candidate: &Relationship| candidate.id == id)
                    {
                        return Err(invalid(rels_part, "duplicate relationship identifier"));
                    }
                    let Some(target) =
                        relationship_attribute(&reader, &element, b"Target", rels_part)?
                    else {
                        if tolerate_malformed {
                            continue;
                        }
                        return Err(invalid(
                            rels_part,
                            "element Relationship is missing attribute Target",
                        ));
                    };
                    let kind = relationship_attribute(&reader, &element, b"Type", rels_part)?
                        .ok_or_else(|| {
                            invalid(rels_part, "element Relationship is missing attribute Type")
                        })?;
                    // External targets are arbitrary URIs, not package-relative paths: they
                    // cannot be resolved against source_part or checked for existence in the
                    // package. Per-feature handling downstream omits whatever consumed them
                    // (e.g. hyperlinks) rather than failing the whole package parse.
                    let target = if external {
                        target
                    } else {
                        let resolved = resolve_target(source_part, &target)
                            .map_err(|message| invalid(rels_part, message))?;
                        match self.resolve_part_name(&resolved) {
                            Some(actual) => actual,
                            // A relationship may point at a part that is not in
                            // the package. That is only fatal for a part this
                            // converter would open: an unconsumed one (a
                            // `calcChain` calculation cache, say) is dropped by
                            // a spreadsheet GUI too, and is reported as an
                            // unconsumed relationship rather than refused.
                            None if tolerate_malformed
                                || !is_required_relationship_target(&kind) =>
                            {
                                resolved
                            }
                            None => {
                                return Err(invalid(
                                    rels_part,
                                    "relationship target part is missing",
                                ));
                            }
                        }
                    };
                    relationships.push(Relationship { id, kind, target });
                }
                Ok(Event::Eof) => break,
                Ok(_) => {}
                Err(error) => {
                    return Err(invalid(
                        rels_part,
                        &format!("malformed relationships XML: {error}"),
                    ));
                }
            }
        }
        Ok(relationships)
    }
}

/// Admits an OPC relationships part before its metadata is read.
///
/// The metadata parser below intentionally tolerates a missing `Id` or
/// `Target` on relationships belonging to an unconsumed part. That fidelity
/// policy must not also make the XML tree permissive: otherwise a
/// `Relationship` nested below arbitrary markup is indistinguishable from a
/// direct OPC relationship to the streaming parser. Every relationship part
/// therefore has exactly one OPC `Relationships` root and only direct OPC
/// `Relationship` children. Both XML spellings of an empty relationship are
/// accepted.
fn validate_relationship_hierarchy(bytes: &[u8], part: &str) -> Result<(), ConvertError> {
    let mut reader = NsReader::from_reader(bytes);
    let mut saw_root = false;
    let mut closed_root = false;
    let mut relationship_open = false;
    let mut declaration_allowed = true;

    loop {
        match reader.read_event() {
            Ok(Event::Decl(declaration)) => {
                if !declaration_allowed {
                    return Err(invalid(
                        part,
                        "XML declaration must appear once before relationships content",
                    ));
                }
                validate_relationship_declaration(&declaration, part)?;
                declaration_allowed = false;
            }
            Ok(Event::Start(element)) => {
                declaration_allowed = false;
                if !saw_root {
                    require_relationships_root(&reader, element.name(), part)?;
                    saw_root = true;
                } else if closed_root {
                    return Err(invalid(
                        part,
                        "relationships XML has an element outside its root",
                    ));
                } else if relationship_open {
                    return Err(invalid(
                        part,
                        "Relationship elements must not contain nested markup",
                    ));
                } else {
                    require_direct_relationship(&reader, element.name(), part)?;
                    relationship_open = true;
                }
            }
            Ok(Event::Empty(element)) => {
                declaration_allowed = false;
                if !saw_root {
                    require_relationships_root(&reader, element.name(), part)?;
                    saw_root = true;
                    closed_root = true;
                } else if closed_root {
                    return Err(invalid(
                        part,
                        "relationships XML has an element outside its root",
                    ));
                } else if relationship_open {
                    return Err(invalid(
                        part,
                        "Relationship elements must not contain nested markup",
                    ));
                } else {
                    require_direct_relationship(&reader, element.name(), part)?;
                }
            }
            Ok(Event::End(element)) => {
                declaration_allowed = false;
                if !saw_root || closed_root {
                    return Err(invalid(
                        part,
                        "relationships XML closes an element that was not open",
                    ));
                }
                if relationship_open {
                    require_direct_relationship(&reader, element.name(), part)?;
                    relationship_open = false;
                } else {
                    require_relationships_root(&reader, element.name(), part)?;
                    closed_root = true;
                }
            }
            Ok(Event::Text(text)) => {
                declaration_allowed = false;
                if !saw_root || closed_root {
                    if contains_non_xml_whitespace(text.as_ref()) {
                        return Err(invalid(
                            part,
                            "relationships XML has text outside its root element",
                        ));
                    }
                } else if contains_non_xml_whitespace(text.as_ref()) {
                    return Err(invalid(
                        part,
                        "relationships XML has meaningful text content",
                    ));
                }
            }
            Ok(Event::CData(text)) => {
                declaration_allowed = false;
                if !saw_root || closed_root {
                    // XML permits whitespace character data around a document
                    // element, but not a CDATA section in its prolog or
                    // epilog.
                    return Err(invalid(
                        part,
                        "relationships XML has text outside its root element",
                    ));
                }
                if contains_non_xml_whitespace(text.as_ref()) {
                    return Err(invalid(
                        part,
                        "relationships XML has meaningful text content",
                    ));
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                declaration_allowed = false;
                if !saw_root || closed_root {
                    return Err(invalid(
                        part,
                        "relationships XML has text outside its root element",
                    ));
                }
                if !reference_is_xml_whitespace(&reference, part)? {
                    return Err(invalid(
                        part,
                        "relationships XML has meaningful text content",
                    ));
                }
            }
            Ok(Event::Eof) => break,
            Ok(_) => declaration_allowed = false,
            Err(error) => {
                return Err(invalid(
                    part,
                    &format!("malformed relationships XML: {error}"),
                ));
            }
        }
    }

    if relationship_open {
        return Err(invalid(part, "Relationship ended before its closing tag"));
    }
    if !saw_root || !closed_root {
        return Err(invalid(
            part,
            "relationships XML is missing its Relationships root element",
        ));
    }
    Ok(())
}

fn require_relationships_root(
    reader: &NsReader<&[u8]>,
    name: quick_xml::name::QName<'_>,
    part: &str,
) -> Result<(), ConvertError> {
    let (namespace, local) = reader.resolver().resolve_element(name);
    if local.as_ref() != b"Relationships"
        || !matches!(
            namespace,
            ResolveResult::Bound(namespace) if namespace.0 == OPC_RELATIONSHIPS_NS
        )
    {
        return Err(invalid(
            part,
            "relationships XML must have an OPC Relationships root element",
        ));
    }
    Ok(())
}

fn require_direct_relationship(
    reader: &NsReader<&[u8]>,
    name: quick_xml::name::QName<'_>,
    part: &str,
) -> Result<(), ConvertError> {
    let (namespace, local) = reader.resolver().resolve_element(name);
    if local.as_ref() != b"Relationship"
        || !matches!(
            namespace,
            ResolveResult::Bound(namespace) if namespace.0 == OPC_RELATIONSHIPS_NS
        )
    {
        return Err(invalid(
            part,
            "relationships XML permits only direct OPC Relationship children",
        ));
    }
    Ok(())
}

fn contains_non_xml_whitespace(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .any(|byte| !matches!(*byte, b' ' | b'\t' | b'\r' | b'\n'))
}

fn reference_is_xml_whitespace(
    reference: &quick_xml::events::BytesRef<'_>,
    part: &str,
) -> Result<bool, ConvertError> {
    let character = if let Some(character) = reference
        .resolve_char_ref()
        .map_err(|error| invalid(part, &format!("invalid XML character reference: {error}")))?
    {
        character
    } else {
        let name = reference
            .decode()
            .map_err(|error| invalid(part, &format!("invalid XML entity encoding: {error}")))?;
        match name.as_ref() {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "apos" => '\'',
            "quot" => '"',
            _ => return Err(invalid(part, &format!("unknown XML entity &{name};"))),
        }
    };
    Ok(matches!(character, ' ' | '\t' | '\r' | '\n'))
}

/// Validates the narrow XML 1.0 declaration profile the relationship parser
/// supports. `quick_xml` exposes declaration fields lazily, so its streaming
/// event alone is not evidence that an XML declaration is well formed.
fn validate_relationship_declaration(
    declaration: &BytesDecl<'_>,
    part: &str,
) -> Result<(), ConvertError> {
    let version = declaration.version().map_err(|error| {
        invalid(
            part,
            &format!("relationships XML declaration is invalid: {error}"),
        )
    })?;
    if version.as_ref() != b"1.0" {
        return Err(invalid(
            part,
            "relationships XML declaration must use XML 1.0",
        ));
    }

    let raw = std::str::from_utf8(declaration.as_ref())
        .map_err(|_| invalid(part, "relationships XML declaration is not valid UTF-8"))?;
    let element = BytesStart::from_content(raw, b"xml".len());
    let mut stage = 0_u8;
    for attribute in element.attributes().with_checks(true) {
        let attribute = attribute.map_err(|error| {
            invalid(
                part,
                &format!("relationships XML declaration is invalid: {error}"),
            )
        })?;
        match (stage, attribute.key.as_ref()) {
            (0, b"version") => stage = 1,
            (1, b"encoding") => {
                if !attribute.value.as_ref().eq_ignore_ascii_case(b"utf-8") {
                    return Err(invalid(
                        part,
                        "relationships XML declaration must declare UTF-8 encoding",
                    ));
                }
                stage = 2;
            }
            (1 | 2, b"standalone") => {
                if !matches!(attribute.value.as_ref(), b"yes" | b"no") {
                    return Err(invalid(
                        part,
                        "relationships XML declaration standalone value must be yes or no",
                    ));
                }
                stage = 3;
            }
            _ => {
                return Err(invalid(
                    part,
                    "relationships XML declaration attributes are invalid or out of order",
                ));
            }
        }
    }
    if stage == 0 {
        return Err(invalid(
            part,
            "relationships XML declaration is missing version",
        ));
    }
    Ok(())
}

/// Reads one of the OPC `Relationship` element's unqualified attributes.
/// Default namespaces never apply to attributes, and a foreign-prefixed
/// attribute with the same local name must not override the package metadata.
fn relationship_attribute(
    reader: &NsReader<&[u8]>,
    element: &quick_xml::events::BytesStart<'_>,
    name: &[u8],
    part: &str,
) -> Result<Option<String>, ConvertError> {
    for candidate in element.attributes().with_checks(true) {
        let candidate =
            candidate.map_err(|error| invalid(part, &format!("invalid XML attribute: {error}")))?;
        if candidate.key.as_ref() == name {
            return candidate
                .decoded_and_normalized_value(XmlVersion::Implicit1_0, reader.decoder())
                .map(|value| Some(value.into_owned()))
                .map_err(|error| invalid(part, &format!("invalid XML attribute value: {error}")));
        }
    }
    Ok(None)
}

#[derive(Clone, Debug, Default)]
struct ContentTypes {
    defaults: BTreeMap<String, String>,
    overrides: BTreeMap<String, String>,
}

impl ContentTypes {
    fn parse(bytes: &[u8], limits: ConversionLimits) -> Result<Self, ConvertError> {
        let part = "[Content_Types].xml";
        let mut reader = Reader::from_reader(bytes);
        let mut content_types = Self::default();
        let mut folded_overrides = BTreeSet::new();
        let mut entries = 0_usize;
        loop {
            match reader.read_event() {
                Ok(Event::Start(element) | Event::Empty(element)) => {
                    match local_name(element.name().as_ref()) {
                        b"Default" => {
                            entries = entries.checked_add(1).ok_or_else(|| {
                                resource(part, "content type entry count overflow")
                            })?;
                            let extension =
                                required_attribute(&reader, &element, b"Extension", part)?;
                            if extension.is_empty()
                                || extension.contains(['/', '\\', '.'])
                                || !extension.is_ascii()
                            {
                                return Err(invalid(part, "content type extension is invalid"));
                            }
                            let key = extension.to_ascii_lowercase();
                            let value =
                                required_attribute(&reader, &element, b"ContentType", part)?;
                            if content_types.defaults.insert(key, value).is_some() {
                                return Err(invalid(part, "duplicate default content type"));
                            }
                        }
                        b"Override" => {
                            entries = entries.checked_add(1).ok_or_else(|| {
                                resource(part, "content type entry count overflow")
                            })?;
                            let package_name =
                                required_attribute(&reader, &element, b"PartName", part)?;
                            let name = package_name.strip_prefix('/').ok_or_else(|| {
                                invalid(part, "override part name must be package-absolute")
                            })?;
                            validate_part_name(name)?;
                            let value =
                                required_attribute(&reader, &element, b"ContentType", part)?;
                            // Part names compare case-insensitively, so two
                            // overrides differing only by case would make a
                            // part's declared type depend on spelling.
                            if !folded_overrides.insert(name.to_ascii_lowercase()) {
                                return Err(invalid(
                                    part,
                                    "duplicate or case-alias override content type",
                                ));
                            }
                            if content_types
                                .overrides
                                .insert(name.to_owned(), value)
                                .is_some()
                            {
                                return Err(invalid(part, "duplicate override content type"));
                            }
                        }
                        _ => {}
                    }
                    if entries > limits.max_zip_entries {
                        return Err(resource(part, "content type entry count exceeds the limit"));
                    }
                }
                Ok(Event::Eof) => break,
                Ok(_) => {}
                Err(error) => {
                    return Err(invalid(
                        part,
                        &format!("malformed content types XML: {error}"),
                    ));
                }
            }
        }
        Ok(content_types)
    }

    fn content_type(&self, part: &str) -> Option<&str> {
        self.overrides
            .get(part)
            .map(String::as_str)
            // An Override part name is compared case-insensitively, like every
            // other OPC part name, so a writer may declare the override under a
            // different case than the relationship spells.
            .or_else(|| {
                self.overrides
                    .iter()
                    .find(|(candidate, _)| candidate.eq_ignore_ascii_case(part))
                    .map(|(_, content_type)| content_type.as_str())
            })
            .or_else(|| {
                std::path::Path::new(part)
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .and_then(|extension| self.defaults.get(&extension.to_ascii_lowercase()))
                    .map(String::as_str)
            })
    }

    fn validate_relationship(
        &self,
        relationship: &Relationship,
        rels_part: &str,
    ) -> Result<(), ConvertError> {
        let expected: &[&str] = match relationship.recognized_kind() {
            Some(RelationshipKind::OfficeDocument) => &[
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
                "application/vnd.ms-excel.sheet.macroEnabled.main+xml",
                "application/vnd.openxmlformats-officedocument.spreadsheetml.template.main+xml",
                "application/vnd.ms-excel.template.macroEnabled.main+xml",
            ],
            Some(RelationshipKind::Worksheet) => {
                &["application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"]
            }
            Some(RelationshipKind::Styles) => {
                &["application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml"]
            }
            Some(RelationshipKind::SharedStrings) => {
                &["application/vnd.openxmlformats-officedocument.spreadsheetml.sharedStrings+xml"]
            }
            Some(RelationshipKind::Table) => {
                &["application/vnd.openxmlformats-officedocument.spreadsheetml.table+xml"]
            }
            None => return Ok(()),
        };
        let actual = self.content_type(&relationship.target).ok_or_else(|| {
            invalid(
                rels_part,
                "relationship target has no declared content type",
            )
        })?;
        if !expected.contains(&actual) {
            return Err(invalid(
                rels_part,
                "relationship target content type does not match its relationship kind",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(super) struct Relationship {
    pub id: String,
    pub kind: String,
    pub target: String,
}

impl Relationship {
    pub(super) fn recognized_kind(&self) -> Option<RelationshipKind> {
        relationship_kind(&self.kind)
    }
}

/// Relationship roles the XLSX importer follows across the OPC package.
///
/// OOXML defines distinct full URIs for transitional and Strict documents.
/// Classifying the complete URI is an integrity boundary: a foreign URI that
/// merely reuses a familiar final path segment must remain opaque.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RelationshipKind {
    OfficeDocument,
    Worksheet,
    Styles,
    SharedStrings,
    Table,
}

fn relationship_kind(kind: &str) -> Option<RelationshipKind> {
    match kind {
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument"
        | "http://purl.oclc.org/ooxml/officeDocument/relationships/officeDocument" => {
            Some(RelationshipKind::OfficeDocument)
        }
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet"
        | "http://purl.oclc.org/ooxml/officeDocument/relationships/worksheet" => {
            Some(RelationshipKind::Worksheet)
        }
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles"
        | "http://purl.oclc.org/ooxml/officeDocument/relationships/styles" => {
            Some(RelationshipKind::Styles)
        }
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/sharedStrings"
        | "http://purl.oclc.org/ooxml/officeDocument/relationships/sharedStrings" => {
            Some(RelationshipKind::SharedStrings)
        }
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/table"
        | "http://purl.oclc.org/ooxml/officeDocument/relationships/table" => {
            Some(RelationshipKind::Table)
        }
        _ => None,
    }
}

#[derive(Clone, Debug)]
pub(super) struct RelationshipInventory {
    pub rels_part: String,
    pub source: String,
    pub relationship: Relationship,
}

pub(super) fn relationships_part(source_part: &str) -> String {
    match source_part.rsplit_once('/') {
        Some((directory, file)) => format!("{directory}/_rels/{file}.rels"),
        None => format!("_rels/{source_part}.rels"),
    }
}

/// Whether the importer opens this part for spreadsheet content, as opposed to
/// carrying it as unconsumed package content in the fidelity report.
fn is_consumed_part(name: &str) -> bool {
    // Folded, because part names resolve case-insensitively: a worksheet stored
    // as `xl/Worksheets/Sheet1.xml` is still opened, so it must not take the
    // relaxed path meant for parts this converter never reads.
    let folded = name.to_ascii_lowercase();
    folded == "[content_types].xml"
        || std::path::Path::new(&folded)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("rels"))
        || matches!(
            folded.as_str(),
            "xl/workbook.xml" | "xl/styles.xml" | "xl/sharedstrings.xml"
        )
        || folded.starts_with("xl/worksheets/")
        || folded.starts_with("xl/tables/")
}

fn is_required_relationship_target(kind: &str) -> bool {
    relationship_kind(kind).is_some()
}

fn starts_with_utf16_bom(content: &[u8]) -> bool {
    matches!(
        content.first_chunk::<2>(),
        Some([0xFF, 0xFE] | [0xFE, 0xFF])
    )
}

fn has_xml_part_name(name: &str) -> bool {
    std::path::Path::new(name).extension().is_some_and(|value| {
        value.eq_ignore_ascii_case("xml") || value.eq_ignore_ascii_case("rels")
    }) || name == "[Content_Types].xml"
        || name == "_rels/.rels"
}

fn validate_part_name(name: &str) -> Result<(), ConvertError> {
    if name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains('?')
        || name.contains('#')
        || name.contains(':')
        || name
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return Err(invalid(name, "non-canonical or unsafe ZIP entry name"));
    }
    let path = std::path::Path::new(name);
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(invalid(name, "unsafe ZIP entry path"));
    }
    Ok(())
}

fn resolve_target(source_part: &str, target: &str) -> Result<String, &'static str> {
    if target.is_empty()
        || target.contains('\\')
        || target.contains(':')
        || target.contains('?')
        || target.contains('#')
    {
        return Err("relationship target is external or malformed");
    }
    // A leading "/" makes the target package-absolute (resolved from the package
    // root) rather than relative to source_part. This is valid per the OPC spec,
    // and is what openpyxl and other common tools always emit.
    let (mut components, relative) = match target.strip_prefix('/') {
        Some(rest) => (Vec::new(), rest),
        None => (
            source_part
                .rsplit_once('/')
                .map_or_else(Vec::new, |(directory, _)| directory.split('/').collect()),
            target,
        ),
    };
    for component in relative.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                if components.pop().is_none() {
                    return Err("relationship target escapes the package root");
                }
            }
            value => components.push(value),
        }
    }
    if components.is_empty() {
        return Err("relationship target resolves to the package root");
    }
    Ok(components.join("/"))
}

fn source_part_for_relationships(rels_part: &str) -> Result<String, ConvertError> {
    if rels_part == "_rels/.rels" {
        return Ok(String::new());
    }
    if let Some(file) = rels_part
        .strip_prefix("_rels/")
        .filter(|file| !file.contains('/'))
    {
        let source_file = file
            .strip_suffix(".rels")
            .ok_or_else(|| invalid(rels_part, "relationship part has an invalid suffix"))?;
        return Ok(source_file.to_owned());
    }
    let (directory, file) = rels_part
        .rsplit_once("/_rels/")
        .ok_or_else(|| invalid(rels_part, "relationship part is not in an _rels directory"))?;
    let source_file = file
        .strip_suffix(".rels")
        .ok_or_else(|| invalid(rels_part, "relationship part has an invalid suffix"))?;
    Ok(format!("{directory}/{source_file}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::{ZipWriter, write::SimpleFileOptions};

    const CONTENT_TYPES: &str = "<?xml version=\"1.0\"?><Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/></Types>";
    const ROOT_RELS: &str = "<?xml version=\"1.0\"?><Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>";

    fn package(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::DEFAULT.compression_method(CompressionMethod::Stored);
        for (name, content) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn minimal_entries() -> [(&'static str, &'static str); 3] {
        [
            ("[Content_Types].xml", CONTENT_TYPES),
            ("_rels/.rels", ROOT_RELS),
            ("xl/workbook.xml", "<workbook/>"),
        ]
    }

    fn relationship_xml(id: &str, kind: &str, target: &str) -> String {
        format!(r#"<Relationship Id="{id}" Type="{kind}" Target="{target}"/>"#)
    }

    fn relationships_xml(children: &str) -> String {
        format!(
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{children}</Relationships>"#
        )
    }

    fn valid_relationship_for(rels_part: &str) -> String {
        if rels_part == "_rels/.rels" {
            relationship_xml(
                "rId1",
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument",
                "xl/workbook.xml",
            )
        } else {
            relationship_xml(
                "rIdMetadata",
                "https://example.test/metadata",
                "metadata.xml",
            )
        }
    }

    fn package_with_relationship_part(rels_part: &str, relationships: &str) -> Vec<u8> {
        if rels_part == "_rels/.rels" {
            package(&[
                ("[Content_Types].xml", CONTENT_TYPES),
                ("_rels/.rels", relationships),
                ("xl/workbook.xml", "<workbook/>"),
            ])
        } else {
            package(&[
                ("[Content_Types].xml", CONTENT_TYPES),
                ("_rels/.rels", ROOT_RELS),
                ("xl/workbook.xml", "<workbook/>"),
                (rels_part, relationships),
            ])
        }
    }

    #[test]
    fn discovers_a_root_level_workbook_and_its_relationship_part() {
        let content_types = "<Types><Override PartName=\"/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/></Types>";
        let root_relationships = "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"workbook.xml\"/></Relationships>";
        let bytes = package(&[
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", root_relationships),
            ("workbook.xml", "<workbook/>"),
            (
                "_rels/Workbook.xml.rels",
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"/>",
            ),
        ]);

        let package = Package::open(&bytes, ConversionLimits::default()).unwrap();
        assert_eq!(package.workbook_part(), "workbook.xml");
        assert_eq!(
            package.relationship_part_name(package.workbook_part()),
            "_rels/Workbook.xml.rels"
        );
        assert_eq!(
            source_part_for_relationships("_rels/workbook.xml.rels").unwrap(),
            "workbook.xml"
        );
        assert_eq!(
            source_part_for_relationships("_rels/nested/_rels/item.xml.rels").unwrap(),
            "_rels/nested/item.xml"
        );
    }

    #[test]
    fn relationship_kind_classifier_accepts_only_exact_transitional_and_strict_uris() {
        for (suffix, expected) in [
            ("officeDocument", RelationshipKind::OfficeDocument),
            ("worksheet", RelationshipKind::Worksheet),
            ("styles", RelationshipKind::Styles),
            ("sharedStrings", RelationshipKind::SharedStrings),
            ("table", RelationshipKind::Table),
        ] {
            for base in [
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/",
                "http://purl.oclc.org/ooxml/officeDocument/relationships/",
            ] {
                assert_eq!(
                    relationship_kind(&format!("{base}{suffix}")),
                    Some(expected)
                );
            }
            assert_eq!(
                relationship_kind(&format!("https://invalid.example/{suffix}")),
                None
            );
        }
    }

    #[test]
    fn root_office_document_selection_requires_an_exact_relationship_uri() {
        const TRANSITIONAL: &str =
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
        const STRICT: &str =
            "http://purl.oclc.org/ooxml/officeDocument/relationships/officeDocument";

        for recognized in [TRANSITIONAL, STRICT] {
            let relationships = ROOT_RELS.replace(TRANSITIONAL, recognized);
            let bytes = package(&[
                ("[Content_Types].xml", CONTENT_TYPES),
                ("_rels/.rels", &relationships),
                ("xl/workbook.xml", "<workbook/>"),
            ]);
            assert_eq!(
                Package::open(&bytes, ConversionLimits::default())
                    .unwrap()
                    .workbook_part(),
                "xl/workbook.xml"
            );
        }

        let spoofed = ROOT_RELS.replace(TRANSITIONAL, "https://invalid.example/officeDocument");
        let bytes = package(&[
            ("[Content_Types].xml", CONTENT_TYPES),
            ("_rels/.rels", &spoofed),
            ("xl/workbook.xml", "<workbook/>"),
        ]);
        let error = Package::open(&bytes, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
        assert!(
            error
                .message
                .contains("officeDocument relationship is missing")
        );
    }

    #[test]
    fn foreign_namespaces_cannot_smuggle_recognized_relationship_metadata() {
        const OFFICE_DOCUMENT: &str =
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
        let cases = [
            format!(
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\" xmlns:evil=\"https://invalid.example/xml\"><evil:Relationship Id=\"rId1\" Type=\"{OFFICE_DOCUMENT}\" Target=\"xl/workbook.xml\"/></Relationships>"
            ),
            format!(
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\" xmlns:evil=\"https://invalid.example/xml\"><Relationship Id=\"rId1\" evil:Type=\"{OFFICE_DOCUMENT}\" Type=\"https://invalid.example/officeDocument\" Target=\"xl/workbook.xml\"/></Relationships>"
            ),
            format!(
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\" xmlns:evil=\"https://invalid.example/xml\"><Relationship evil:Id=\"rId1\" Type=\"{OFFICE_DOCUMENT}\" Target=\"xl/workbook.xml\"/></Relationships>"
            ),
            format!(
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\" xmlns:evil=\"https://invalid.example/xml\"><Relationship Id=\"rId1\" Type=\"{OFFICE_DOCUMENT}\" evil:Target=\"xl/workbook.xml\"/></Relationships>"
            ),
        ];

        for relationships in cases {
            let bytes = package(&[
                ("[Content_Types].xml", CONTENT_TYPES),
                ("_rels/.rels", &relationships),
                ("xl/workbook.xml", "<workbook/>"),
            ]);
            let error = Package::open(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(
                error.code,
                ConvertErrorCode::InvalidPackage,
                "{relationships}"
            );
        }
    }

    #[test]
    fn relationship_parts_require_one_opc_root_with_direct_relationship_children() {
        const OPC_NS: &str = "http://schemas.openxmlformats.org/package/2006/relationships";
        let nested = relationship_xml("rIdNested", "https://example.test/nested", "nested.xml");

        for rels_part in [
            "_rels/.rels",
            "xl/_rels/workbook.xml.rels",
            "xl/worksheets/_rels/sheet1.xml.rels",
        ] {
            let direct = valid_relationship_for(rels_part);
            let wrapped = format!(
                r#"<Relationships xmlns="{OPC_NS}"><wrapper>{direct}</wrapper></Relationships>"#
            );
            let outer = direct
                .strip_suffix("/>")
                .expect("test relationship must use an empty-element spelling");
            let nested_relationship = format!(
                r#"<Relationships xmlns="{OPC_NS}">{outer}>{nested}</Relationship></Relationships>"#
            );
            let wrong_root = format!(r#"<wrapper xmlns="{OPC_NS}">{direct}</wrapper>"#);
            let wrong_namespace = format!(
                r#"<Relationships xmlns="https://example.test/relationships">{direct}</Relationships>"#
            );
            let external_text = format!("unexpected{}", relationships_xml(&direct));
            let external_whitespace_reference = format!("&#x20;{}", relationships_xml(&direct));
            let declaration_inside_root = format!(
                r#"<Relationships xmlns="{OPC_NS}">{direct}<?xml version="1.0"?></Relationships>"#
            );
            let declaration_after_root =
                format!(r#"{}<?xml version="1.0"?>"#, relationships_xml(&direct));
            let duplicate_declaration = format!(
                r#"<?xml version="1.0"?><?xml version="1.0"?>{}"#,
                relationships_xml(&direct)
            );
            let missing_declaration_version = format!(r"<?xml?>{}", relationships_xml(&direct));
            let xml_11_declaration =
                format!(r#"<?xml version="1.1"?>{}"#, relationships_xml(&direct));
            let duplicate_declaration_attribute = format!(
                r#"<?xml version="1.0" version="1.1"?>{}"#,
                relationships_xml(&direct)
            );
            let unknown_declaration_attribute = format!(
                r#"<?xml version="1.0" feature="future"?>{}"#,
                relationships_xml(&direct)
            );
            let invalid_standalone = format!(
                r#"<?xml version="1.0" standalone="maybe"?>{}"#,
                relationships_xml(&direct)
            );
            let non_utf8_declaration = format!(
                r#"<?xml version="1.0" encoding="UTF-16"?>{}"#,
                relationships_xml(&direct)
            );

            for (description, relationships, expected_message) in [
                (
                    "missing root",
                    String::new(),
                    "missing its Relationships root",
                ),
                (
                    "wrong root",
                    wrong_root,
                    "must have an OPC Relationships root",
                ),
                (
                    "wrong root namespace",
                    wrong_namespace,
                    "must have an OPC Relationships root",
                ),
                (
                    "wrapped relationship",
                    wrapped,
                    "permits only direct OPC Relationship children",
                ),
                (
                    "nested relationship",
                    nested_relationship,
                    "must not contain nested markup",
                ),
                ("text outside root", external_text, "text outside its root"),
                (
                    "character reference outside root",
                    external_whitespace_reference,
                    "text outside its root",
                ),
                (
                    "declaration inside root",
                    declaration_inside_root,
                    "XML declaration must appear once before",
                ),
                (
                    "declaration after root",
                    declaration_after_root,
                    "XML declaration must appear once before",
                ),
                (
                    "duplicate declaration",
                    duplicate_declaration,
                    "XML declaration must appear once before",
                ),
                (
                    "declaration without version",
                    missing_declaration_version,
                    "relationships XML declaration is invalid",
                ),
                (
                    "XML 1.1 declaration",
                    xml_11_declaration,
                    "declaration must use XML 1.0",
                ),
                (
                    "duplicate declaration attribute",
                    duplicate_declaration_attribute,
                    "relationships XML declaration is invalid",
                ),
                (
                    "unknown declaration attribute",
                    unknown_declaration_attribute,
                    "declaration attributes are invalid or out of order",
                ),
                (
                    "invalid standalone declaration",
                    invalid_standalone,
                    "standalone value must be yes or no",
                ),
                (
                    "non-UTF-8 declaration",
                    non_utf8_declaration,
                    "must declare UTF-8 encoding",
                ),
            ] {
                let error = Package::open(
                    &package_with_relationship_part(rels_part, &relationships),
                    ConversionLimits::default(),
                )
                .unwrap_err();
                assert_eq!(
                    error.code,
                    ConvertErrorCode::InvalidPackage,
                    "{rels_part}: {description}"
                );
                assert!(
                    error.message.contains(expected_message),
                    "{rels_part}: {description}: {}",
                    error.message
                );
            }
        }
    }

    #[test]
    fn relationship_hierarchy_accepts_start_and_empty_forms() {
        const OFFICE_DOCUMENT: &str =
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
        for relationship in [
            relationship_xml("rId1", OFFICE_DOCUMENT, "xl/workbook.xml"),
            format!(
                r#"<Relationship Id="rId1" Type="{OFFICE_DOCUMENT}" Target="xl/workbook.xml"></Relationship>"#
            ),
        ] {
            Package::open(
                &package_with_relationship_part("_rels/.rels", &relationships_xml(&relationship)),
                ConversionLimits::default(),
            )
            .unwrap();
        }

        let prefixed = format!(
            r#"<opc:Relationships xmlns:opc="http://schemas.openxmlformats.org/package/2006/relationships"><opc:Relationship Id="rId1" Type="{OFFICE_DOCUMENT}" Target="xl/workbook.xml"></opc:Relationship></opc:Relationships>"#
        );
        Package::open(
            &package_with_relationship_part("_rels/.rels", &prefixed),
            ConversionLimits::default(),
        )
        .unwrap();

        let referenced_whitespace = relationships_xml(&format!(
            "&#x20;{}&#x9;",
            relationship_xml("rId1", OFFICE_DOCUMENT, "xl/workbook.xml")
        ));
        Package::open(
            &package_with_relationship_part("_rels/.rels", &referenced_whitespace),
            ConversionLimits::default(),
        )
        .unwrap();

        for relationships in [
            "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"/>"
                .to_owned(),
            relationships_xml(""),
        ] {
            Package::open(
                &package_with_relationship_part("custom/_rels/metadata.xml.rels", &relationships),
                ConversionLimits::default(),
            )
            .unwrap();
        }
    }

    #[test]
    fn unconsumed_relationships_still_tolerate_missing_import_metadata() {
        let relationships = relationships_xml(
            r#"<Relationship Type="https://example.test/metadata" Target="metadata.xml"/><Relationship Type="https://example.test/metadata"/>"#,
        );
        Package::open(
            &package_with_relationship_part("custom/_rels/metadata.xml.rels", &relationships),
            ConversionLimits::default(),
        )
        .unwrap();
    }

    #[test]
    fn relationship_hierarchy_uses_xml_whitespace_rules() {
        assert!(!contains_non_xml_whitespace(b" \t\r\n"));
        assert!(contains_non_xml_whitespace(b"\x0b"));
        assert!(contains_non_xml_whitespace(b"\x0c"));
    }

    #[test]
    fn required_target_detection_requires_an_exact_relationship_uri() {
        const CONTENT_TYPES_WITH_WORKSHEET: &str = "<Types><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/worksheets/missing.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/></Types>";
        let relationship = |kind: &str| {
            format!(
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"{kind}\" Target=\"worksheets/missing.xml\"/></Relationships>"
            )
        };

        let spoofed = relationship("https://invalid.example/worksheet");
        let bytes = package(&[
            ("[Content_Types].xml", CONTENT_TYPES_WITH_WORKSHEET),
            ("_rels/.rels", ROOT_RELS),
            ("xl/workbook.xml", "<workbook/>"),
            ("xl/_rels/workbook.xml.rels", &spoofed),
        ]);
        Package::open(&bytes, ConversionLimits::default()).unwrap();

        for recognized in [
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet",
            "http://purl.oclc.org/ooxml/officeDocument/relationships/worksheet",
        ] {
            let relationships = relationship(recognized);
            let bytes = package(&[
                ("[Content_Types].xml", CONTENT_TYPES_WITH_WORKSHEET),
                ("_rels/.rels", ROOT_RELS),
                ("xl/workbook.xml", "<workbook/>"),
                ("xl/_rels/workbook.xml.rels", &relationships),
            ]);
            let error = Package::open(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
            assert!(error.message.contains("target part is missing"));
        }
    }

    #[test]
    fn content_type_validation_requires_an_exact_relationship_uri() {
        const CONTENT_TYPES_WITH_FOREIGN_STYLES: &str = "<Types><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/xl/styles.xml\" ContentType=\"application/xml\"/></Types>";
        let relationship = |kind: &str| {
            format!(
                "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rStyles\" Type=\"{kind}\" Target=\"styles.xml\"/></Relationships>"
            )
        };
        let spoofed = relationship("https://invalid.example/styles");
        let bytes = package(&[
            ("[Content_Types].xml", CONTENT_TYPES_WITH_FOREIGN_STYLES),
            ("_rels/.rels", ROOT_RELS),
            ("xl/workbook.xml", "<workbook/>"),
            ("xl/_rels/workbook.xml.rels", &spoofed),
            ("xl/styles.xml", "<styleSheet/>"),
        ]);
        Package::open(&bytes, ConversionLimits::default()).unwrap();

        for recognized in [
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles",
            "http://purl.oclc.org/ooxml/officeDocument/relationships/styles",
        ] {
            let relationships = relationship(recognized);
            let bytes = package(&[
                ("[Content_Types].xml", CONTENT_TYPES_WITH_FOREIGN_STYLES),
                ("_rels/.rels", ROOT_RELS),
                ("xl/workbook.xml", "<workbook/>"),
                ("xl/_rels/workbook.xml.rels", &relationships),
                ("xl/styles.xml", "<styleSheet/>"),
            ]);
            let error = Package::open(&bytes, ConversionLimits::default()).unwrap_err();
            assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
            assert!(error.message.contains("content type does not match"));
        }
    }

    #[test]
    fn missing_consumed_kind_target_on_an_unconsumed_part_remains_tolerated() {
        let content_types = "<Types><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml\"/><Override PartName=\"/custom/missing.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml\"/></Types>";
        let custom_relationships = "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet\" Target=\"missing.xml\"/></Relationships>";
        let bytes = package(&[
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", ROOT_RELS),
            ("xl/workbook.xml", "<workbook/>"),
            ("custom/metadata.xml", "<metadata/>"),
            ("custom/_rels/metadata.xml.rels", custom_relationships),
        ]);

        Package::open(&bytes, ConversionLimits::default()).unwrap();
    }

    #[test]
    fn target_resolution_stays_inside_package() {
        assert_eq!(
            resolve_target("xl/worksheets/sheet1.xml", "../tables/table1.xml").unwrap(),
            "xl/tables/table1.xml"
        );
        assert!(resolve_target("xl/workbook.xml", "../../outside").is_err());
        assert!(resolve_target("xl/workbook.xml", "https://example.com").is_err());
    }

    #[test]
    fn resolves_package_absolute_targets() {
        // openpyxl (and other common tools) always write worksheet/table/chart/comment
        // relationships as package-absolute targets, e.g. Target="/xl/worksheets/sheet1.xml".
        assert_eq!(
            resolve_target("xl/workbook.xml", "/xl/worksheets/sheet1.xml").unwrap(),
            "xl/worksheets/sheet1.xml"
        );
        assert_eq!(
            resolve_target("xl/worksheets/sheet1.xml", "/xl/tables/table1.xml").unwrap(),
            "xl/tables/table1.xml"
        );
        assert!(resolve_target("xl/workbook.xml", "/").is_err());
    }

    #[test]
    fn rejects_external_officedocument_relationship() {
        let external = "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"https://example.com/workbook.xml\" TargetMode=\"External\"/></Relationships>";
        let bytes = package(&[
            ("[Content_Types].xml", CONTENT_TYPES),
            ("_rels/.rels", external),
            ("xl/workbook.xml", "<workbook/>"),
        ]);
        let error = Package::open(&bytes, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
    }

    #[test]
    fn accepts_external_relationships_outside_the_officedocument_kind() {
        // An ordinary external hyperlink shouldn't take down the whole package -- it's up to
        // per-feature handling downstream to decide whether it can represent it.
        let with_hyperlink = "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"xl/workbook.xml\"/><Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink\" Target=\"https://example.com/\" TargetMode=\"External\"/></Relationships>";
        let bytes = package(&[
            ("[Content_Types].xml", CONTENT_TYPES),
            ("_rels/.rels", with_hyperlink),
            ("xl/workbook.xml", "<workbook/>"),
        ]);
        let package = Package::open(&bytes, ConversionLimits::default()).unwrap();
        let relationships = package
            .relationships("_rels/.rels", "", ConversionLimits::default())
            .unwrap();
        let hyperlink = relationships
            .iter()
            .find(|relationship| relationship.id == "rId2")
            .unwrap();
        assert_eq!(hyperlink.target, "https://example.com/");
    }

    #[test]
    fn rejects_document_types_before_semantic_parsing() {
        let bytes = package(&[
            ("[Content_Types].xml", CONTENT_TYPES),
            ("_rels/.rels", ROOT_RELS),
            (
                "xl/workbook.xml",
                "<!DOCTYPE workbook [<!ENTITY payload \"value\">]><workbook/>",
            ),
        ]);
        let error = Package::open(&bytes, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::UnsupportedPackage);
    }

    #[test]
    fn rejects_unsafe_and_case_alias_entry_names() {
        let mut traversal = minimal_entries().to_vec();
        traversal.push(("../escape.xml", "<escape/>"));
        let error = Package::open(&package(&traversal), ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);

        let mut alias = minimal_entries().to_vec();
        alias.push(("XL/workbook.xml", "<workbook/>"));
        let error = Package::open(&package(&alias), ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
    }

    #[test]
    fn rejects_relationship_content_type_mismatch() {
        let mismatched = "<Types><Override PartName=\"/xl/workbook.xml\" ContentType=\"application/xml\"/></Types>";
        let bytes = package(&[
            ("[Content_Types].xml", mismatched),
            ("_rels/.rels", ROOT_RELS),
            ("xl/workbook.xml", "<workbook/>"),
        ]);
        let error = Package::open(&bytes, ConversionLimits::default()).unwrap_err();
        assert_eq!(error.code, ConvertErrorCode::InvalidPackage);
    }

    #[test]
    fn accepts_template_workbook_content_types_and_detects_template_macros() {
        for (content_type, macro_enabled) in [
            (
                "application/vnd.openxmlformats-officedocument.spreadsheetml.template.main+xml",
                false,
            ),
            (
                "application/vnd.ms-excel.template.macroEnabled.main+xml",
                true,
            ),
        ] {
            let types = format!(
                "<?xml version=\"1.0\"?><Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\"><Override PartName=\"/xl/workbook.xml\" ContentType=\"{content_type}\"/></Types>"
            );
            let bytes = package(&[
                ("[Content_Types].xml", &types),
                ("_rels/.rels", ROOT_RELS),
                ("xl/workbook.xml", "<workbook/>"),
            ]);
            let package = Package::open(&bytes, ConversionLimits::default()).unwrap();
            assert_eq!(package.is_macro_enabled(), macro_enabled, "{content_type}");
        }
    }

    #[test]
    fn enforces_entry_and_xml_event_budgets() {
        let bytes = package(&minimal_entries());
        let limits = ConversionLimits {
            max_zip_entries: 2,
            ..ConversionLimits::default()
        };
        assert_eq!(
            Package::open(&bytes, limits).unwrap_err().code,
            ConvertErrorCode::ResourceLimit
        );

        let limits = ConversionLimits {
            max_xml_events: 1,
            ..ConversionLimits::default()
        };
        assert_eq!(
            Package::open(&bytes, limits).unwrap_err().code,
            ConvertErrorCode::ResourceLimit
        );
    }

    #[test]
    fn relationship_budget_is_package_global() {
        let workbook_rels = "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\"><Relationship Id=\"rMetadata\" Type=\"http://example.test/metadata\" Target=\"metadata.xml\"/></Relationships>";
        let bytes = package(&[
            ("[Content_Types].xml", CONTENT_TYPES),
            ("_rels/.rels", ROOT_RELS),
            ("xl/workbook.xml", "<workbook/>"),
            ("xl/_rels/workbook.xml.rels", workbook_rels),
            ("xl/metadata.xml", "<metadata/>"),
        ]);
        let limits = ConversionLimits {
            max_relationships: 1,
            ..ConversionLimits::default()
        };
        assert_eq!(
            Package::open(&bytes, limits).unwrap_err().code,
            ConvertErrorCode::ResourceLimit
        );
    }
}
