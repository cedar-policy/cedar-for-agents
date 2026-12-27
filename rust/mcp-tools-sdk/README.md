# MCP Tools SDK

This crate contains an SDK for parsing and manipulating Model Context Protocol (MCP) tool descriptions. Specifically, the SDK is designed in a way in which any MCP tool description can be parsed into a generic `ToolDescription` struct which allows for meta-mcp tools to process the tool descriptions without needing to know the exact structure of each concrete mcp tool.

## Example Usage

`mcp_tool.json`
```json
{
    "name": "MyCoolTool",
    "description": "A cool tool made by me!",
    "inputSchema": {
        "type": "object",
        "properties": {
            "cool_attr": { "type": "string" }
        },
        "required": ["cool_attr"]
    }
}
```


```rust
use mcp_tools_sdk::description::ToolDescription;

fn main() {
    let tool = ToolDescription::from_json_file("mcp_tool.json").expect("Tool description should have parsed.");
    println!("{}: {}", tool.name(), tool.description().unwrap_or(""))
}
```

## Validation

`ToolDescription::validate_input` and `validate_output` (and the `ServerDescription` versions) check
each value against its schema's type. Object members that `properties` does not declare (checked
against `additionalProperties`), and arguments or results the tool does not declare, are checked in
ascending name order, so the same input always gives the same result.

Validation checks each part of a value against each `$ref` definition at most once per call (a
definition with no child schema, such as `{"type": "integer"}`, is checked directly each time it is
reached) and builds the typed value only along the alternatives that matched. So even recursive `anyOf`, `oneOf`
and `type`-list schemas take a number of steps linear in the number of nodes of the value, for a
given schema. The first phase, which decides whether the value is accepted, visits at most
`V x S x U` schema nodes, plus sorting each object's members, where `V` is the number of nodes of
the value, `S` the number of schema node positions (definitions included) and `U` the larger of 1
and the largest number of alternatives of any union. The second phase, which builds the typed
value, visits at most `V x (L + U)` nodes, where `L` is the number of nodes on the longest chain of
`$ref` and union nodes with no array, tuple or object step between them. In both bounds, `V`
counts each argument's value nodes once for each parameter declaration that checks it; with unique
parameter names this is the number of value nodes.

Definitions whose `$ref`s refer back to themselves without stepping into an array element, tuple
element or object member, such as `{"anyOf": [{"$ref": "#/$defs/T"}, {"type": "integer"}]}` for
`T`, still load. A call that reaches such a cycle stops at the first repeated `$ref` with
`ValidationError::RecursiveReference(details)`, where `details.name()` is the definition's name;
later alternatives of the unions on the way are not tried. The cycle is found after it has been
walked once, so a ring of definitions too long for the thread's stack still overflows it.

## Value validation

Validation also checks these JSON Schema value keywords:

| Keyword | Checked on |
|---|---|
| `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum` | numbers |
| `minLength`, `maxLength` | strings, counted in Unicode scalar values (`"é"` is 1, `"e\u0301"` is 2) |
| `minItems`, `maxItems`, `uniqueItems` | arrays |
| `const` | every value |

A keyword applies only to values of its JSON type, as in JSON Schema: `minimum` ignores a string
value. String lengths apply whatever the string's `format` or `enum`. A value that fails a keyword
gives `ValidationError::ConstraintViolated(details)`. Call `details.keyword()` for the keyword name
and `details.value()` for the first 100 Unicode scalar values of the value's compact JSON (object
members sorted by name, numbers as written). An error inside the value, such as a wrong type, is
reported first. A call that would reach a `$ref` cycle consuming no input (see Validation) does not
fail with `RecursiveReference` when a value keyword stops it first.

With value keywords, a schema that carries value keywords is two nodes in the bounds described under
Validation, its keyword check and the node it wraps: `S` counts both positions, and `L` counts its
keyword check as a node on the chain of `$ref` and union nodes. The steps also include comparing
`const` and `uniqueItems` values. Each value node's equality key is built once per call and shared.

Loading a description builds the validator's view of each schema object once, so its memory is
linear in the number of schema objects the loader reads. A clone of a `Property`,
`PropertyTypeDef`, `ToolDescription` or `ServerDescription` shares that view instead of copying it.

A check belongs to the `Property` or `PropertyTypeDef` whose schema declared it, and travels with it
through clones and into types built in code. A `PropertyType` carries no checks of its own. So a
parsed property placed in a new `PropertyType::Object` keeps its checks, while
`Property::new(name, required, parsed.property_type().clone(), description)` keeps only the checks
of the nested object properties that the public type holds, at the public type's positions, and
drops the parsed property's own keywords and those written directly on its `items`, alternatives,
tuple elements or `additionalProperties` schema. Where the public type has fewer positions than the
schema, checks move with it: a collapsed `prefixItems` array's public type is
`Array { element: items }`, so a rebuilt property checks the `items` schema's nested properties at
every index, the prefix indices included, and drops the prefix's own. For example, with
`"prefixItems": [{"type": "object", "properties": {"a": {"type": "integer"}}}]` and
`"items": {"type": "object", "properties": {"a": {"type": "integer", "minimum": 10}}}`, the parsed
property accepts `[{"a": 1}, {"a": 10}]` and the rebuilt one refuses it (`minimum`).

Keywords are read on every schema the SDK parses: a top-level input or output property, a nested
object property, `items`, an `additionalProperties` schema, an `anyOf` or `oneOf` alternative, a
schema object inside a `type` list, and a `$defs` definition of the server `result`, the tool,
`inputSchema` or `outputSchema`. A `$ref` uses the definition in scope at validation (input or
output, then tool, then server or caller), and keywords beside the `$ref` and in the definition
both apply. Keywords beside a `type` list, `anyOf` or `oneOf` apply once to the value after an
alternative has matched. For `prefixItems`:

- with `items: false` (a tuple), each element is checked against its own schema;
- when `items` is a schema and every `prefixItems` entry has the same SDK type as `items`, element
  `i` is checked against `prefixItems[i]` and later elements against `items`;
- otherwise the element schemas are not checked, but the array's own `minItems`, `maxItems`,
  `uniqueItems` and `const` are.

Numbers are compared exactly on the JSON number as written: `1E2`, `100` and `100.0` are equal, and
`0.1` is not rounded. `const` and `uniqueItems` compare numbers the same way, compare object members
regardless of order, and keep array order and JSON types distinct (`1`, `"1"` and `true` differ).

A description fails to load, with an error naming the keyword, when a bound is not a number, a
bound or a number inside `const` is outside the range described under Limits, a count
(`minLength`, `maxLength`, `minItems`, `maxItems`) is not a whole number from 0 to
18446744073709551615 (`2`, `2.0` and `2e0` all mean 2), or `uniqueItems` is not a boolean.

### Limits

- `oneOf` selects the first alternative that accepts the value; it does not check that exactly one
  does. `pattern` is not checked. Both are follow-ups under
  [#244](https://github.com/cedar-policy/cedar-for-agents/issues/244), and both can admit a value a
  full JSON Schema validator would reject.
- A schema reads one of `type`, `anyOf`, `oneOf` and `$ref`, in that order whatever the order of
  its members, and ignores the others. The value keywords of that schema still apply. The root
  `inputSchema` and `outputSchema` objects read only `properties`, `required` and `$defs`.
- `enum` is read only beside `"type": "string"`; a non-string `type`, or a `"string"` entry in a
  `type` list, ignores it. `format` is likewise dropped beside a `"string"` entry of a `type` list,
  so `{"type": ["string", "null"], "format": "date-time"}` accepts any string. `required` covers
  only names listed in `properties`.
- `integer` accepts what fits an `i64` written without a fraction or exponent: `5` passes, `5.0`
  and integers outside the `i64` range fail.
- Numeric bounds do not apply to `"format": "decimal"` strings, which are JSON strings.
- The bound check is exact on the JSON number. The schema generator may afterwards encode a
  `float` through `f64`, and with `numbers_as_decimal` every `float` and `number` as a decimal with
  4 places, so a value that passed `"exclusiveMaximum": 0.1` (for example `0.09999`) can reach the
  Cedar request as `0.1000`.
- Exact comparison needs the number's exponent, after removing trailing zeros, to fit in a 64-bit
  signed integer. A bound or a number inside `const` outside that range stops the description from
  loading. An argument number outside it, such as `1e9223372036854775808`, fails every bound,
  `const` and `uniqueItems: true` that has to compare it, even in a one-element array. JSON Schema
  refuses such a number too for `const` and for a bound it does not meet, such as `maximum` for
  `1e9223372036854775808`. The refusal is wrong for a bound it meets, such as `minimum` for that
  number or `"maximum": 1` for `0.1e-9223372036854775808`, and for `uniqueItems` when the items
  are distinct. Where no such keyword applies it validates as before.
- The draft-04 / OpenAPI 3.0 boolean form `"exclusiveMinimum": true` (and `exclusiveMaximum`) is
  ignored, so `minimum` and `maximum` stay inclusive beside it.
- Loading reads a schema object once per place it is used. A `type` list that names `"object"` or
  `"array"` more than once reads the same `properties`, `additionalProperties` or `items` once per
  entry, so nesting such lists makes loading take time exponential in their depth, as before value
  keywords were checked. Loading also runs the existing check that `$ref`-only definitions do not
  form a cycle, which takes time cubic in the length of a chain of definitions that are each only a
  `$ref` to the next.
- Not checked, for example: `multipleOf`, `format` values other than `date`, `date-time`,
  `duration`, `ipv4`, `ipv6` and `decimal`, `minProperties`, `maxProperties`,
  `patternProperties`, `propertyNames`, `contains`, `minContains`, `maxContains`,
  `dependentRequired`, `dependentSchemas`, `if`/`then`/`else`, `not`, `allOf`,
  `unevaluatedItems` and `unevaluatedProperties`.
