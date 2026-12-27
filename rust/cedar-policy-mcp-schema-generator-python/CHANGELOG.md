# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed
- Breaking: with crate `mcp-tools-sdk`'s value validation (#244), tool descriptions with a malformed JSON Schema value keyword (for example `"minimum": "0"` or `"maxLength": -1`) no longer load. Schema and request generation then return the error `Invalid tool descriptions: failed to parse JSON`, which does not name the keyword, where they generated a schema or a request before. A value keyword written on the root `inputSchema` or `outputSchema` object is not read, so a malformed one there still loads.
- Breaking: request generation now checks those value keywords, as crate `cedar-policy-mcp-schema-generator`'s `RequestGenerator::generate_request` does (#244). An argument that fails one, such as `-1` under `"minimum": 0`, gives a request generation error that names the keyword where a request was built before, and an `anyOf`, `oneOf` or `type` list can select a later alternative, which changes the request's `typeChoiceN` field.

## [0.9.0] - 2026-12-17

Version upgrade to crate `cedar-policy-mcp-schema-generator` v0.9.0.

## [0.8.0] - 2026-11-17

Version upgrade to crate `cedar-policy-mcp-schema-generator` v0.8.0.

### Changed
- Requires Python 3.10 or later (previously 3.9).

## [0.7.0] - 2026-10-22

Version upgrade to crate `cedar-policy-mcp-schema-generator` v0.7.0.

## [0.6.1] - 2026-09-23

Version upgrade to crate `cedar-policy-mcp-schema-generator` v0.6.1.

## [0.6.0] - 2026-06-15

Initial release of `cedar-policy-mcp-schema-generator`, the Python bindings for crate `cedar-policy-mcp-schema-generator` v0.6.0.
