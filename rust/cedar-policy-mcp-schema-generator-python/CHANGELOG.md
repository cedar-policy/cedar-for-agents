# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `generate_request` returns `contextJson`, the context of the request in Cedar's JSON format. The converted tool arguments are under `input`, so the result can be used to evaluate policies that refer to them (#243).

### Changed
- `generate_request` returns an error when the context cannot be represented in Cedar's JSON format, e.g., when a tool argument is named `__entity`, `__extn` or `__expr` (#243).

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
