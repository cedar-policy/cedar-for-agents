# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `ServerDescription::validate_input_with` and `validate_output_with` accept a worker-owned `data::ValidationScratch`. Both return owned results. Calling `scratch.recycle(input)` or `scratch.recycle_output(output)` returns the result's containers for reuse. Scratch retains the most recently recycled tree's containers. Recycling drops unused capacity buckets. The scratch's workspace, which holds the traversal stack, the memo, union and cycle tables, and the buffers for present parameters and sorted member names, is made by the first validation that reaches a tool's parameters and keeps its high-water capacity until scratch is dropped.

### Changed
- Breaking: `ValidationError` has a new variant, `RecursiveReference`, for a call that reaches a `$ref` cycle consuming no part of the value (see Fixed). `RecursiveReferenceError::name()` gives the definition's name. The definitions involved still load; only a call that reaches the cycle fails. Exhaustive matches on `ValidationError` must handle the new variant.
- Validation is memoized: each part of a value is checked against each `$ref` definition at most once per call (a definition with no child schema, such as `{"type": "integer"}`, is checked directly each time it is reached), and typed values are built only along the alternatives that matched. Recursive `anyOf`, `oneOf` and `type`-list schemas, which could take time exponential in the value's depth, now take a number of steps linear in the number of nodes of the value for a given schema. The first phase, which decides whether the value is accepted, visits at most `V x S x U` schema nodes plus sorting object members (`V` the value's nodes, `S` the schema's node positions with definitions, `U` the larger of 1 and the largest number of alternatives of any union). The second phase, which builds the typed value, visits at most `V x (L + U)` nodes (`L` the longest chain of `$ref` and union nodes with no array, tuple or object step between them). In both bounds `V` counts each argument's value nodes once for each parameter declaration that checks it, which with unique parameter names is the number of value nodes.
- Breaking: object members that `properties` does not declare (checked against `additionalProperties`), and undeclared arguments or results, are checked in ascending name order, so the same input always gives the same result. Before, that order changed from run to run, and with it the result whenever more than one such member or argument could decide it: which member an error names, the error variant, and whether the call reached a `$ref` cycle and overflowed the stack. So a call `main` accepted on some runs can now fail on every run, and one that overflowed on some runs can now pass. For example, for an object whose members are tuples whose second element is such a cycle, in a union with a `{}` fallback, `{"a": [1, 0], "b": ["x", 0]}` passed on some runs and overflowed on others, and now always fails with `RecursiveReference`; `{"a": ["x", 0], "b": [1, 0]}` overflowed on some runs and passed on others, and now always passes through the `{}` fallback.

### Fixed
- A `$ref` cycle that consumes no input now gives an error instead of overflowing the stack, for cycles that fit in the stack; a longer ring of definitions still overflows, as before.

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
