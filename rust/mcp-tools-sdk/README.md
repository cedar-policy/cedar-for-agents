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
