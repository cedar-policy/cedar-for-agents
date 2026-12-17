# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.6.0] - 2026-12-17

### Changed
- `DeclaredObjectShape` now records the declared property names in `property_names: Vec<SmolStr>`, replacing the `properties_empty` field. `properties_empty()` is now a method, and the struct is no longer `Copy`. Consumers need the names to tell whether a declared property has the same name as the type the schema generator uses for the object's tags (#267).

## [0.5.0] - 2026-10-22

### Changed
- `TypedValue::Object` now carries a `declared_shape: DeclaredObjectShape` field recording the object's declared schema (whether it declared any properties and whether it declared `additionalProperties`), so consumers can encode the object consistently with its declaration rather than inspecting which keys the runtime value happens to carry.

## [0.4.1] - 2026-09-21

### Fixed
- `tools/call` request deserializer now accepts the MCP-standard field names `name`/`arguments` in addition to the legacy `tool`/`args`. Mixing conventions (e.g. `name` with `args`) is rejected.

## [0.4.0] - 2026-05-26

### Changed
- Moved some inner error types of the `err` out of the public API. Callers should only be able to differentiate top-level error kinds and display their representation.

### Fixed
- `PropertyType::Decimal` validation properly rejects inputs such as `1-0.2` and `-01.2` (`-` in the numbers and negative number with leading zeroes).
- JSON parser now decodes JSON escape sequences in JSON strings.
- Malformed `additionalProperties` schemas now return a deserialization error instead of being silently ignored.
- Tuple schemas (`prefixItems` with `items: false`) inside type-array unions (e.g., `"type": ["null", "array"]`) are now correctly parsed as tuples instead of open arrays.

## [0.3.0] - 2026-05-12

### Added:
- Adds support for parsing and type validation of requests to (`Input` struct) and responses from (`Output` struct) MCP servers for the `tools/call` procedure.
- Adds translation of tuple definitions in JSON Schema to `PropertyType::Tuple`.

### Changed:
- Types arrays in JSON Schemas are translated to union of types instead of tuples.

### Fixed:
- Fixed parsing of JSON Schema type arrays containing `"object"` or `"array"` (e.g., `"type": ["null", "object"]`). Previously, only primitive types were supported in type arrays.

## [0.2.0] - 2025-12-05

### Added:
- Adds `Unknown` `PropertyType` to represent when a property's (sub-)type is not provided.

### Fixed:
- Fixed a bug in MCP Tool description parser that would reject legal JSON schemas when the schemas included
array and property types that are unspecified.

## [0.1.0] - 2025-11-11
- Initial release of `mcp-tools-sdk`.
