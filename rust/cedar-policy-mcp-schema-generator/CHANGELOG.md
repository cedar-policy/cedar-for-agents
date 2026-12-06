# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- `RequestGenerator::generate_request` can now fail with `mcp-tools-sdk`'s new `RecursiveReference` validation error, through `RequestGeneratorError::MCPValidationError`, for an argument or supplied tool result that reaches a `$ref` cycle consuming no part of the value, where it overflowed the stack before (a ring of definitions too long for the stack still overflows).
- With `mcp-tools-sdk`'s value validation (#244), `RequestGenerator::generate_request` no longer builds a request when an argument, or a supplied tool result, fails a JSON Schema value keyword such as `minimum` or `maxLength`. A supplied result is validated even when `include_outputs` is off.
- If an earlier alternative of an `anyOf`, a `oneOf` (which selects its first match) or an SDK `type` list fails one of its value keywords, a later alternative can be selected, which changes the `typeChoiceN` field in the request's context. A keyword beside the union itself rejects the value instead and never changes the index.
- Some arguments or supplied results that reach such a `$ref` cycle now produce a request, because a value keyword fails before the cycle is reached.
- Bounds are checked exactly on the JSON number. The request may still encode a `float` through `f64`, and with `numbers_as_decimal` every `float` and `number` as a decimal with 4 places, so a value that passed a bound (for example `0.09999` under `"exclusiveMaximum": 0.1`) can appear in the request at or past it (`0.1000`).
- Breaking: `mcp-tools-sdk` now refuses to load a tool description whose value keyword is malformed (#244): a numeric bound that is not a number, such as `"minimum": "0"`, a number in a bound or in `const` outside the supported range, a count keyword such as `maxLength` that is not a whole number from 0 to 18446744073709551615 (for example `-1` or `1.5`), or a `uniqueItems` that is not a boolean. The CLI's `generate` and `authorize` commands then fail with the loader's `DeserializationError`, whose help line names the keyword, where they worked before. A value keyword written on the root `inputSchema` or `outputSchema` object is not read, so a malformed one there still loads. A description that loads generates the same Cedar schema as before.

## [0.9.0] - 2026-12-17

### Added
- Tool, property and `$defs` (JSON subschemas) names that are not valid Cedar identifiers (e.g. `get-weather`, `@odata.type`, names with spaces or colons) are now accepted. The generator derives a valid identifier for the namespace and type names it emits, keeping the original name on action ids and record attribute keys. Names that are already valid identifiers are unchanged, so schemas for such names do not change (#267).

### Fixed
- The request generator emitted tag values that are entities (enum or object values of `additionalProperties`) with an entity type named after the tag's key, e.g. `...::m::k`. The schema declares them as `...::m::mTag`, so policies on those tag values never matched. They now use the declared tag type, including the renamed one described below.
- An object with `additionalProperties` and a property named `<object>Tag` (e.g. `foo` with a property `fooTag`) made generation fail with a conflicting name error, because the entity type for the object's tags is named `<object>Tag` and is declared next to the types of its properties. In that case only, the tag type is now named `CDRG26___Tag_<object>` (e.g. `CDRG26___Tag_foo`) and the property keeps its name. Tag types of all other objects are unchanged (#278).

### Changed
- The generated schema shape changes for names that are not valid identifiers: the namespace and type names for those are now prefixed with `CDRG26__` and hex-escaped (e.g. `get-weather` becomes namespace `CDRG26__get_2d_weather`), where generation previously failed. Names that are already valid identifiers and do not start with `CDRG26__` are unaffected. A name that is a valid identifier but starts with `CDRG26__` is now escaped, which changes its generated name; such names are expected to be rare (#267).

### Dependencies
- Bumped `cedar-policy-core` dependency to `=4.16.0` (Cedar Language Version 4.7).

## [0.8.0] - 2026-11-17

### Changed
- Bumped `cedar-policy-core` dependency to `=4.15.0` (Cedar Language Version 4.7). Types from `cedar-policy-core` appear in the public API (e.g. `SchemaGenerator::new` takes a `Fragment<RawName>`), so callers that pass these types must also move to `cedar-policy-core` 4.15.0.

## [0.7.0] - 2026-10-22

### Added
- Adds `inline_empty_records` option (CLI flag `--inline-empty-records`) to encode object properties whose shape is an empty record (no `properties` and no `additionalProperties`) inline as the Cedar record type `{}`, instead of emitting a named type declaration and referencing it. An empty record has no attributes, so this does not lose modeling information; it only reduces the size of the generated schema.

### Fixed
- The request generator now encodes an object the same way the schema generator declared it. The encoding decision (inline record, record, or entity-with-tags) is made from the declared schema, not from whether the runtime value happens to carry properties or additional keys. Previously, with `inline_empty_records` or `objects_as_records`, a tool whose parameter declared `additionalProperties` (or only optional properties) was rejected by request validation when the caller supplied an empty object, because the schema declared a named type while the request emitted a record `{}`.

## [0.6.1] - 2026-09-22

### Fixed
- `SchemaGenerator` now stays in a good state even when `add_actions_from_server_description` / `add_action_from_tool_description` fails due to malformed tool descriptions.
- The `authorize` command now reports the correct diagnostic code and help text when the resource argument is missing.

## [0.6.0] - 2026-05-26

### Added
- Adds `deduplicate_entity_types` option to consolidate equivalent enum entity types (same name and variants) and leaf entity types (entities where all attributes are of base type, i.e. no nested entity) into a single definition at the lowest common ancestor namespace.

### Changed
- Translation of JSON numbers to Cedar decimals does not special case integers (represents both `10` and `10.0` as `10.0000`)

### Fixed
- Float entity IDs now use a canonical lossless representation, fixing whole-number floats missing a decimal point and extreme values producing excessively long EIDs.
- In the request generator, property names containing `::` in MCP tool inputs are now rejected. The schema generator already errored on such names; this fix makes the request generator consistent.

## [0.5.0] - 2026-05-12

### Added
- Adds the ability to convert a MCP tool request (and optionally response) to a Cedar request and entity data compliant to the generated Schema.
- Adds support for JSON Schema tuples in MCP tool schemas, which are translated to a record of projections.


### Changed
- Type arrays in MCP tool schemas now result in records of optional fields (encoding union of types), rather than records of projections (encoding tuples).

### Fixed

- Generated JSON format schemas now correctly reference common types using `EntityOrCommon` instead `Entity`.

## [0.4.0] - 2025-12-05

 - Initial release of `cedar-policy-mcp-schema-generator`.
