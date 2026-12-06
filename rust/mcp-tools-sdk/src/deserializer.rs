/*
 * Copyright Cedar Contributors
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *      https://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use super::constraints::{CheckedProperty, CheckedType};
use super::data::{Input, Output};
use super::description::{
    Parameters, Property, PropertyType, PropertyTypeDef, ServerDescription, ToolDescription,
};
use super::err::{ContentType, DeserializationError};
use super::parser::json_value::{LocatedString, LocatedValue};

use linked_hash_map::LinkedHashMap;
use smol_str::SmolStr;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Deserialize an MCP `tools/list` json response into a `ServerDescription`
#[expect(clippy::needless_pass_by_value, reason = "Better interface.")]
pub(crate) fn server_description_from_json_value(
    json_value: LocatedValue,
) -> Result<ServerDescription, DeserializationError> {
    if json_value.is_object() {
        match json_value.get("result") {
            Some(result) => {
                let tools_json = result.get("tools").ok_or_else(|| {
                    DeserializationError::missing_attribute(result, "tools", Vec::new())
                })?;
                let tools = tools_json.get_array().ok_or_else(|| DeserializationError::unexpected_type(
                    tools_json,
                    "Expected `tools` attribute of MCP tool_list response to be an array of MCP tool descriptions.",
                    ContentType::ServerDescription
                ))?;
                Ok(ServerDescription::new(
                    tools
                        .iter()
                        .map(tool_description_from_json_value_inner)
                        .collect::<Result<Vec<_>, _>>()?
                        .into_iter(),
                    typedefs_from_json_value(result.get("$defs"), ContentType::ToolParameters)?,
                ))
            }
            None => Ok(ServerDescription::new(
                std::iter::once(tool_description_from_json_value_inner(&json_value)?),
                HashMap::new(),
            )),
        }
    } else {
        let tools = json_value.get_array().ok_or_else(|| DeserializationError::unexpected_type(
            &json_value,
            "Expected either a JSON object containing an MCP list_tool response, a JSON array of tool descriptions, or a JSON object describing a single MCP tool.",
            ContentType::ServerDescription
        ))?;
        Ok(ServerDescription::new(
            tools
                .iter()
                .map(tool_description_from_json_value_inner)
                .collect::<Result<Vec<_>, _>>()?
                .into_iter(),
            HashMap::new(),
        ))
    }
}

/// Deserialize an MCP Tool Description json into a `ToolDescription`
#[expect(clippy::needless_pass_by_value, reason = "Better interface.")]
pub(crate) fn tool_description_from_json_value(
    json_value: LocatedValue,
) -> Result<ToolDescription, DeserializationError> {
    // Public interface consumes the value, but ref is sufficient for deserialization
    tool_description_from_json_value_inner(&json_value)
}

fn tool_description_from_json_value_inner(
    json_value: &LocatedValue,
) -> Result<ToolDescription, DeserializationError> {
    let tool_obj = json_value.get_object().ok_or_else(|| {
        DeserializationError::unexpected_type(
            json_value,
            "Expected a JSON object containing an MCP tool description.",
            ContentType::ToolDescription,
        )
    })?;
    let name = tool_obj
        .get("name")
        .ok_or_else(|| DeserializationError::missing_attribute(json_value, "name", Vec::new()))?;
    let name = name.get_smolstr().ok_or_else(|| {
        DeserializationError::unexpected_type(
            name,
            "Expected `name` attribute of a MCP tool description to be a String.",
            ContentType::ToolDescription,
        )
    })?;
    let inputs = get_value_from_map(tool_obj, &["parameters", "inputSchema"]).ok_or_else(|| {
        DeserializationError::missing_attribute(
            json_value,
            "parameters",
            vec!["inputSchema".to_string()],
        )
    })?;
    let inputs = parameters_from_json_value(inputs)?;
    let outputs = tool_obj
        .get("outputSchema")
        .map(parameters_from_json_value)
        .transpose()?
        .unwrap_or_else(|| Parameters::new(Vec::new(), HashMap::new()));
    let type_defs = typedefs_from_json_value(tool_obj.get("$defs"), ContentType::ToolParameters)?;
    let description = tool_obj
        .get("description")
        .map(|json| {
            json.get_string().ok_or_else(|| {
                DeserializationError::unexpected_type(
                    json,
                    "Expected `description` attribute of a MCP Tool Description to be a string.",
                    ContentType::ToolDescription,
                )
            })
        })
        .transpose()?;
    Ok(ToolDescription::new(
        name,
        inputs,
        outputs,
        type_defs,
        description,
    ))
}

fn parameters_from_json_value(
    json_value: &LocatedValue,
) -> Result<Parameters, DeserializationError> {
    // Unwrap "json" wrapper it exists
    let json_value = json_value.get("json").unwrap_or(json_value);
    let params_obj = json_value.get_object().ok_or_else(|| {
        DeserializationError::unexpected_type(
            json_value,
            "Expected Input/Output schema of a MCP Tool Description to be a JSON object.",
            ContentType::ToolParameters,
        )
    })?;
    let type_defs = typedefs_from_json_value(params_obj.get("$defs"), ContentType::ToolParameters)?;
    let required =
        required_from_json_value(params_obj.get("required"), ContentType::ToolParameters)?;
    let properties = properties_from_json_value(
        params_obj.get("properties"),
        &required,
        ContentType::ToolParameters,
    )?;
    Ok(Parameters::new(properties, type_defs))
}

fn typedefs_from_json_value(
    json_value: Option<&LocatedValue>,
    content_type: ContentType,
) -> Result<HashMap<SmolStr, PropertyTypeDef>, DeserializationError> {
    let type_defs = json_value.map(|json_value| {
        let defs = json_value.get_object().ok_or_else(|| DeserializationError::unexpected_type(
            json_value,
            "Expected attribute `$defs` to be a JSON object mapping type names to JSON Type Schemas.",
            content_type
        ))?;
        defs.iter()
            .map(|(name, val)| {
                let name = name.to_smolstr();
                let description = val.get("description").and_then(|desc| desc.get_string());
                schema_from_json_value(val).map(|(ptype, checked)| {
                    (
                        name.clone(),
                        PropertyTypeDef::with_checked(name, ptype, description, Arc::new(checked)),
                    )
                })
            })
            .collect::<Result<_, _>>()
    }).unwrap_or_else(|| Ok(HashMap::new()))?;
    typedefs_are_well_founded(&type_defs)?;
    Ok(type_defs)
}

#[inline(never)]
fn required_from_json_value(
    json_value: Option<&LocatedValue>,
    content_type: ContentType,
) -> Result<HashSet<SmolStr>, DeserializationError> {
    json_value
        .map(|json_value| {
            if let Some(reqs) = json_value.get_array() {
                reqs.iter()
                    .map(|req| {
                        req.get_smolstr().ok_or_else(|| {
                            DeserializationError::unexpected_type(
                                req,
                                "Expected element of `required` to be a string.",
                                content_type,
                            )
                        })
                    })
                    .collect::<Result<_, _>>()
            } else if json_value.get_bool() == Some(false) {
                Ok(HashSet::new())
            } else {
                Err(DeserializationError::unexpected_type(
                    json_value,
                    "Expected `required` attribute to be a JSON array of strings.",
                    content_type,
                ))
            }
        })
        .unwrap_or_else(|| Ok(HashSet::new()))
}

fn properties_from_json_value(
    json_value: Option<&LocatedValue>,
    required: &HashSet<SmolStr>,
    content_type: ContentType,
) -> Result<Vec<Property>, DeserializationError> {
    json_value
        .map(|json_value| {
            if let Some(props_obj) = json_value.get_object() {
                // A plain loop rather than an iterator adapter: loading recurses through here
                // once per nested object, and the loop keeps that level's stack frames small.
                let mut properties = Vec::with_capacity(props_obj.len());
                for (name, ptype_json) in props_obj {
                    let name = name.to_smolstr();
                    let required = required.contains(&name);
                    properties.push(property_from_json_value(ptype_json, name, required)?);
                }
                Ok(properties)
            } else if json_value.get_bool() == Some(false) {
                Ok(Vec::new())
            } else {
                Err(DeserializationError::unexpected_type(
                    json_value,
                    "Expected `properties` attribute to be a JSON object.",
                    content_type,
                ))
            }
        })
        .unwrap_or_else(|| Ok(Vec::new()))
}

fn property_from_json_value(
    json_value: &LocatedValue,
    name: SmolStr,
    required: bool,
) -> Result<Property, DeserializationError> {
    let description = property_description(json_value)?;
    let (prop_type, checked) = schema_from_json_value(json_value)?;
    Ok(Property::with_checked(
        name,
        required,
        prop_type,
        description,
        Arc::new(checked),
    ))
}

/// The `description` of a property's schema object, if it has one.
#[inline(never)]
fn property_description(json_value: &LocatedValue) -> Result<Option<String>, DeserializationError> {
    json_value
        .get("description")
        .map(|desc_json| {
            desc_json.get_string().ok_or_else(|| {
                DeserializationError::unexpected_type(
                    desc_json,
                    "Expected `description` attribute to be a string.",
                    ContentType::Property,
                )
            })
        })
        .transpose()
}

/// A schema node as the public [`PropertyType`] and the validator's [`CheckedType`], built in the
/// same walk. The public half is built exactly as before value keywords were checked.
type Schema = (PropertyType, CheckedType);

/// `property_from_json_value`, for tests of other modules.
#[cfg(test)]
pub(crate) fn test_property_from_json_value(
    json_value: &LocatedValue,
    name: SmolStr,
    required: bool,
) -> Result<Property, DeserializationError> {
    property_from_json_value(json_value, name, required)
}

/// Extract the `PropertyType` from a json value.
#[cfg(test)]
fn property_type_from_json_value(
    json_value: &LocatedValue,
) -> Result<PropertyType, DeserializationError> {
    schema_from_json_value(json_value).map(|(ptype, _)| ptype)
}

/// The constraint-free `Schema` of a public type with no children (scalars and enums).
fn leaf(ptype: PropertyType) -> Schema {
    let checked = CheckedType::plain(&ptype);
    (ptype, checked)
}

/// A new `CheckedType` node built by the loader from its children.
fn built(checked: CheckedType) -> CheckedType {
    #[cfg(test)]
    crate::constraints::node_counter::built();
    checked
}

/// Extract the `PropertyType` and its `CheckedType` from a json value. The node's own value
/// keywords are read after its type, so a type error is still reported first.
///
/// Loading recurses through this function once per schema level, so it does as little as it can:
/// the branch is picked in [`schema_of_object`] and each branch is a separate function, none of
/// them inlined here, so a level's stack frames hold only what the branch it takes needs.
fn schema_from_json_value(json_value: &LocatedValue) -> Result<Schema, DeserializationError> {
    // Should be a JSON Schema Object like {"type": "string", "format": "date""}
    let Some(ptype_obj) = json_value.get_object() else {
        return Err(not_a_schema_object(json_value));
    };
    let schema = schema_of_object(json_value, ptype_obj)?;
    with_value_keywords(schema, ptype_obj)
}

/// The type of the schema object `ptype_obj`, without its own value keywords. Branch priority is
/// `type`, then `anyOf`/`oneOf`, then `$ref`.
#[inline(never)]
fn schema_of_object(
    json_value: &LocatedValue,
    ptype_obj: &LinkedHashMap<LocatedString, LocatedValue>,
) -> Result<Schema, DeserializationError> {
    if let Some(type_json) = ptype_obj.get("type") {
        match type_json.get_str() {
            Some("array") => property_type_from_json_array_def(ptype_obj),
            Some("object") => object_from_json_map(ptype_obj),
            Some(name) => scalar_from_type_name(name, type_json, ptype_obj),
            // The type is not a simple string, it should be an array
            None => union_type_of_json_value(type_json, ptype_obj),
        }
    } else if let Some(union_json) = get_value_from_map(ptype_obj, &["anyOf", "oneOf"]) {
        union_from_json_value(json_value, union_json)
    } else if let Some(ref_json) = ptype_obj.get("$ref") {
        ref_from_json_value(ref_json)
    } else {
        Ok(leaf(PropertyType::Unknown))
    }
}

/// Wrap the checked half of `schema` in the value keywords of its schema object `map`, if it
/// declares any. Called after the node's children are loaded, out of line, so the keyword parser's
/// locals are never on the stack while the loader recurses.
#[inline(never)]
fn with_value_keywords(
    schema: Schema,
    map: &LinkedHashMap<LocatedString, LocatedValue>,
) -> Result<Schema, DeserializationError> {
    let (ptype, checked) = schema;
    Ok((ptype, checked.constrained_by(map)?))
}

#[inline(never)]
fn not_a_schema_object(json_value: &LocatedValue) -> DeserializationError {
    DeserializationError::unexpected_type(
        json_value,
        "Expected Property Type Schema to be a JSON object.",
        ContentType::Property,
    )
}

/// A schema whose `type` is a string other than `array` and `object`.
#[inline(never)]
fn scalar_from_type_name(
    name: &str,
    type_json: &LocatedValue,
    ptype_obj: &LinkedHashMap<LocatedString, LocatedValue>,
) -> Result<Schema, DeserializationError> {
    Ok(match name {
        "boolean" => leaf(PropertyType::Bool),
        "integer" => leaf(PropertyType::Integer),
        "float" => leaf(PropertyType::Float),
        "number" => leaf(PropertyType::Number),
        "string" => {
            if let Some(enum_json) = ptype_obj.get("enum") {
                leaf(enum_from_json_value(enum_json)?)
            } else if let Some(format_json) = ptype_obj.get("format") {
                leaf(property_type_of_format(format_json)?)
            } else {
                leaf(PropertyType::String)
            }
        }
        "null" => leaf(PropertyType::Null),
        _ => return Err(DeserializationError::unexpected_value(
            type_json,
            "Expected one of: `boolean`, `integer`, `float`, `number`, `string`, `null`, `array`, `object`.",
            ContentType::PropertyType
        )),
    })
}

/// The alternatives of an `anyOf` or `oneOf` schema, in declared order.
#[inline(never)]
fn union_from_json_value(
    json_value: &LocatedValue,
    union_json: &LocatedValue,
) -> Result<Schema, DeserializationError> {
    let Some(typ_arr) = union_json.get_array() else {
        return Err(union_not_an_array(json_value));
    };
    let mut types = Vec::with_capacity(typ_arr.len());
    let mut checked_types = Vec::with_capacity(typ_arr.len());
    for alternative in typ_arr {
        let (ptype, checked) = schema_from_json_value(alternative)?;
        types.push(ptype);
        checked_types.push(checked);
    }
    Ok((
        PropertyType::Union { types },
        built(CheckedType::Union {
            types: checked_types,
        }),
    ))
}

#[inline(never)]
fn union_not_an_array(json_value: &LocatedValue) -> DeserializationError {
    DeserializationError::unexpected_type(
        json_value,
        "Expected `anyOf` or `oneOf` attribute to be an array of JSON Schemas.",
        ContentType::PropertyType,
    )
}

/// A `$ref` schema.
#[inline(never)]
fn ref_from_json_value(ref_json: &LocatedValue) -> Result<Schema, DeserializationError> {
    let s = ref_json.get_str().ok_or_else(|| {
        DeserializationError::unexpected_type(
            ref_json,
            "Expected `$ref` attribute to be a string.",
            ContentType::PropertyType,
        )
    })?;
    let s = s.strip_prefix("#/$defs/").ok_or_else(|| {
        DeserializationError::unexpected_value(
            ref_json,
            "Expected `$ref` attribute to begin with `#/$defs/`",
            ContentType::Property,
        )
    })?;
    Ok((
        PropertyType::Ref { name: s.into() },
        built(CheckedType::Ref { name: s.into() }),
    ))
}

/// The `object` type described by a schema object map (its `required`, `properties` and
/// `additionalProperties`). The map's own value keywords are not read here. Each property's
/// checked tree is shared with the parent, not copied.
#[inline(never)]
fn object_from_json_map(
    map: &LinkedHashMap<LocatedString, LocatedValue>,
) -> Result<Schema, DeserializationError> {
    let required = required_from_json_value(map.get("required"), ContentType::ToolParameters)?;
    let properties = properties_from_json_value(
        map.get("properties"),
        &required,
        ContentType::ToolParameters,
    )?;
    object_with_properties(map, properties)
}

/// The rest of [`object_from_json_map`] once its properties are loaded: `additionalProperties`,
/// then both halves of the object.
#[inline(never)]
fn object_with_properties(
    map: &LinkedHashMap<LocatedString, LocatedValue>,
    properties: Vec<Property>,
) -> Result<Schema, DeserializationError> {
    let (additional_properties, additional) = additional_properties_from_map(map)?;
    let checked_properties = properties
        .iter()
        .map(|prop| CheckedProperty {
            name: prop.name.clone(),
            required: prop.required,
            ty: Arc::clone(&prop.checked),
        })
        .collect();
    Ok((
        PropertyType::Object {
            properties,
            additional_properties,
        },
        built(CheckedType::Object {
            properties: checked_properties,
            additional,
        }),
    ))
}

/// Parse `additionalProperties` from a JSON Schema object map.
/// Returns `None` for booleans/null (or absent), and propagates errors for malformed schemas.
#[expect(
    clippy::type_complexity,
    reason = "The public and the checked half of one optional schema."
)]
#[inline(never)]
fn additional_properties_from_map(
    map: &LinkedHashMap<LocatedString, LocatedValue>,
) -> Result<(Option<Box<PropertyType>>, Option<Box<CheckedType>>), DeserializationError> {
    match map.get("additionalProperties") {
        Some(json) if json.is_bool() || json.is_null() => Ok((None, None)),
        Some(json) => {
            let (ptype, checked) = schema_from_json_value(json)?;
            Ok((Some(Box::new(ptype)), Some(Box::new(checked))))
        }
        None => Ok((None, None)),
    }
}

/// An array whose element schema is not checked: `Array { Unknown }` on both sides.
fn unknown_array() -> Schema {
    (
        PropertyType::Array {
            element_ty: Box::new(PropertyType::Unknown),
        },
        built(CheckedType::Array {
            element: Box::new(built(CheckedType::Unknown)),
            prefix: Vec::new(),
        }),
    )
}

/// Generate a [`PropertyType`] when the JSON value's is like `{"type": "array", "items": {...} }`.
/// Depending on whether there is `prefixItems` and `"items": "false"`, this results in a
/// [`PropertyType::Tuple`] or a [`PropertyType::Array`].
///
/// The checked half follows the branch taken, not the public result: a closed tuple checks each
/// element against its own schema; a collapse (every prefix type equals the `items` type) checks
/// element `i` against `prefixItems[i]` and later elements against `items`; any other `prefixItems`
/// array checks no element schema. The map's own value keywords are not read here.
#[inline(never)]
fn property_type_from_json_array_def(
    ptype_obj: &LinkedHashMap<LocatedString, LocatedValue>,
) -> Result<Schema, DeserializationError> {
    let prefix_items = ptype_obj.get("prefixItems").and_then(|v| v.get_array());
    let items_json = ptype_obj.get("items");

    if let Some(prefix) = prefix_items {
        array_from_prefix_items(prefix, items_json)
    } else {
        // No prefixItems — standard array handling
        items_json.map_or_else(|| Ok(unknown_array()), array_from_items)
    }
}

/// An array schema with `prefixItems`: a closed tuple, a collapsed array, or an array whose
/// element schemas are not checked.
#[inline(never)]
fn array_from_prefix_items(
    prefix: &[LocatedValue],
    items_json: Option<&LocatedValue>,
) -> Result<Schema, DeserializationError> {
    let mut prefix_types: Vec<PropertyType> = Vec::with_capacity(prefix.len());
    let mut prefix_checked: Vec<CheckedType> = Vec::with_capacity(prefix.len());
    for element in prefix {
        let (ptype, checked) = schema_from_json_value(element)?;
        prefix_types.push(ptype);
        prefix_checked.push(checked);
    }

    match items_json {
        // items: false means closed tuple
        Some(items) if items.get_bool() == Some(false) => Ok((
            PropertyType::Tuple {
                types: prefix_types,
            },
            built(CheckedType::Tuple {
                types: prefix_checked,
            }),
        )),
        // items is a schema — check if all prefixItems match it, collapse to array
        Some(items) if items.is_object() => {
            let (items_type, items_checked) = schema_from_json_value(items)?;
            if prefix_types.iter().all(|t| *t == items_type) {
                Ok((
                    PropertyType::Array {
                        element_ty: Box::new(items_type),
                    },
                    built(CheckedType::Array {
                        element: Box::new(items_checked),
                        prefix: prefix_checked,
                    }),
                ))
            } else {
                Ok(unknown_array())
            }
        }
        // items absent or items: true — open-ended, not a tuple
        _ => Ok(unknown_array()),
    }
}

/// An array schema with `items` and no `prefixItems`.
#[inline(never)]
fn array_from_items(items_json: &LocatedValue) -> Result<Schema, DeserializationError> {
    if items_json.is_object() {
        let (items_type, items_checked) = schema_from_json_value(items_json)?;
        Ok((
            PropertyType::Array {
                element_ty: Box::new(items_type),
            },
            built(CheckedType::Array {
                element: Box::new(items_checked),
                prefix: Vec::new(),
            }),
        ))
    } else if items_json.is_bool() || items_json.is_null() {
        Ok(unknown_array())
    } else {
        Err(DeserializationError::unexpected_type(
            items_json,
            "Expected `items` attribute to be a JSON Schema (object) describing the type of array items.",
            ContentType::PropertyType,
        ))
    }
}

#[inline(never)]
fn enum_from_json_value(enum_json: &LocatedValue) -> Result<PropertyType, DeserializationError> {
    let enum_variants = enum_json.get_array().ok_or_else(|| {
        DeserializationError::unexpected_type(
            enum_json,
            "Expected `enum` attributed to be a JSON array of strings.",
            ContentType::PropertyType,
        )
    })?;
    let variants = enum_variants
        .iter()
        .map(|variant| {
            variant.get_smolstr().ok_or_else(|| {
                DeserializationError::unexpected_type(
                    variant,
                    "Expected element of `enum` attribute to be a string.",
                    ContentType::PropertyType,
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if variants.is_empty() {
        Err(DeserializationError::unexpected_value(
            enum_json,
            "Expected non-empty list of variants for `enum` attribute.",
            ContentType::PropertyType,
        ))
    } else {
        Ok(PropertyType::Enum { variants })
    }
}

#[inline(never)]
fn property_type_of_format(
    format_json: &LocatedValue,
) -> Result<PropertyType, DeserializationError> {
    match format_json.get_str() {
        Some("date") => Ok(PropertyType::Datetime),
        Some("date-time") => Ok(PropertyType::Datetime),
        Some("duration") => Ok(PropertyType::Duration),
        Some("ipv4") => Ok(PropertyType::IpAddr),
        Some("ipv6") => Ok(PropertyType::IpAddr),
        Some("decimal") => Ok(PropertyType::Decimal),
        Some(_) => Ok(PropertyType::String),
        None => Err(DeserializationError::unexpected_type(
            format_json,
            "Expected `format` attribute to be a string.",
            ContentType::PropertyType,
        )),
    }
}

/// Returns a [`PropertyType::Union { types }`] if the json value `type_json`
/// represents a type union.
/// Return [`PropertyType::Unknown`] if the json value is a boolean or `null`.
/// Otherwise, throws a `DeserializationError`.
///
/// The containing schema's own value keywords are not read here: the caller wraps the union in
/// them once, so they are not also attached inside the `array` or `object` alternatives built from
/// the same schema.
#[inline(never)]
fn union_type_of_json_value(
    type_json: &LocatedValue,
    top_typ: &LinkedHashMap<LocatedString, LocatedValue>,
) -> Result<Schema, DeserializationError> {
    if let Some(types_json) = type_json.get_array() {
        let mut types = Vec::with_capacity(types_json.len());
        let mut checked_types = Vec::with_capacity(types_json.len());
        for ty_json in types_json {
            let (ptype, checked) =
                tuple_type_element_of_json_value_array_element(ty_json, top_typ)?;
            types.push(ptype);
            checked_types.push(checked);
        }
        Ok((
            PropertyType::Union { types },
            built(CheckedType::Union {
                types: checked_types,
            }),
        ))
    } else if type_json.is_bool() || type_json.is_null() {
        Ok(leaf(PropertyType::Unknown))
    } else {
        Err(DeserializationError::unexpected_type(
            type_json,
            "Expected `type` attribute to be a string.",
            ContentType::PropertyType,
        ))
    }
}

#[inline(never)]
fn tuple_type_element_of_json_value_array_element(
    ty_json: &LocatedValue,
    top_typ: &LinkedHashMap<LocatedString, LocatedValue>,
) -> Result<Schema, DeserializationError> {
    match ty_json.get_str() {
        Some("boolean") => Ok(leaf(PropertyType::Bool)),
        Some("integer") => Ok(leaf(PropertyType::Integer)),
        Some("float") => Ok(leaf(PropertyType::Float)),
        Some("number") => Ok(leaf(PropertyType::Number)),
        Some("string") => Ok(leaf(PropertyType::String)),
        Some("null") => Ok(leaf(PropertyType::Null)),
        Some("object") => object_from_json_map(top_typ),
        Some("array") => property_type_from_json_array_def(top_typ),
        Some(_) => Err(DeserializationError::unexpected_value(
            ty_json,
            "Expected one of: `boolean`, `integer`, `float`, `number`, `string`, `null`, `array`, `object`.",
            ContentType::PropertyType
        )),
        // A schema object in the list (SDK extension) carries its own value keywords.
        None => schema_from_json_value(ty_json)
    }
}

fn get_value_from_map<'a, T: AsRef<str>>(
    map: &'a LinkedHashMap<LocatedString, LocatedValue>,
    key_aliases: &[T],
) -> Option<&'a LocatedValue> {
    key_aliases.iter().find_map(|key| map.get(key.as_ref()))
}

/// Deserialize an MCP `tools/call` json request into an `Input`
///
/// Per the [MCP specification](https://modelcontextprotocol.io/specification/draft/server/tools#calling-tools),
/// the standard field names are `params.name` and `params.arguments`.
/// For backwards compatibility, the legacy aliases `params.tool` and `params.args` are also accepted.
/// Mixing conventions (e.g. `name` with `args`) is rejected.
pub(crate) fn mcp_tool_input_from_json_value(
    json_value: &LocatedValue,
) -> Result<Input, DeserializationError> {
    let obj = json_value.get_object().ok_or_else(|| {
        DeserializationError::unexpected_type(
            json_value,
            "MCP `tools/call` request should be an object",
            ContentType::ToolInputRequest,
        )
    })?;
    let params = obj
        .get("params")
        .ok_or_else(|| DeserializationError::missing_attribute(json_value, "params", vec![]))?;
    let params_obj = params.get_object().ok_or_else(|| {
        DeserializationError::unexpected_type(
            json_value,
            "MCP `tools/call` request \"params\" attribute should be an object",
            ContentType::ToolInputRequest,
        )
    })?;

    // Reject mixed field name conventions
    let has_name = params_obj.get("name").is_some();
    let has_tool = params_obj.get("tool").is_some();
    let has_arguments = params_obj.get("arguments").is_some();
    let has_args = params_obj.get("args").is_some();
    if (has_name && has_args) || (has_tool && has_arguments) {
        return Err(DeserializationError::unexpected_value(
            params,
            "Cannot mix field name conventions: use either `name`/`arguments` (MCP standard) or `tool`/`args` (legacy), not a combination.",
            ContentType::ToolInputRequest,
        ));
    }

    let tool = get_value_from_map(params_obj, &["name", "tool"])
        .ok_or_else(|| DeserializationError::missing_attribute(params, "name", vec![]))?;
    let tool = tool.get_smolstr().ok_or_else(|| {
        DeserializationError::unexpected_type(
            tool,
            "Expected \"name\" attribute to be a string",
            ContentType::ToolInputRequest,
        )
    })?;
    let args = get_value_from_map(params_obj, &["arguments", "args"])
        .ok_or_else(|| DeserializationError::missing_attribute(params, "arguments", vec![]))?;
    let args = args.get_object().ok_or_else(|| {
        DeserializationError::unexpected_type(
            args,
            "Expected \"arguments\" attribute to be an object",
            ContentType::ToolInputRequest,
        )
    })?;
    let args = args
        .iter()
        .map(|(k, v)| (k.to_smolstr(), v.clone()))
        .collect();
    Ok(Input { name: tool, args })
}

/// Deserialize an MCP `tools/call` json response into an `Output`
pub(crate) fn mcp_tool_output_from_json_value(
    json_value: &LocatedValue,
) -> Result<Output, DeserializationError> {
    let obj = json_value.get_object().ok_or_else(|| {
        DeserializationError::unexpected_type(
            json_value,
            "MCP `tools/call` response should be an object",
            ContentType::ToolOutputResponse,
        )
    })?;
    let result = obj
        .get("result")
        .ok_or_else(|| DeserializationError::missing_attribute(json_value, "result", vec![]))?;
    let result_obj = result.get_object().ok_or_else(|| {
        DeserializationError::unexpected_type(
            result,
            "MCP `tools/call` response \"result\" attribute should be an object",
            ContentType::ToolOutputResponse,
        )
    })?;
    let content = result_obj.get("structuredContent").ok_or_else(|| {
        DeserializationError::missing_attribute(result, "structuredContent", vec![])
    })?;
    let results = content.get_object().ok_or_else(|| {
        DeserializationError::unexpected_type(
            content,
            "MCP `tools/call` response `\"structuredContent\"` is expected to be an object",
            ContentType::ToolOutputResponse,
        )
    })?;
    let results = results
        .iter()
        .map(|(k, v)| (k.to_smolstr(), v.clone()))
        .collect();
    Ok(Output { results })
}

fn typedefs_are_well_founded(
    type_defs: &HashMap<SmolStr, PropertyTypeDef>,
) -> Result<(), DeserializationError> {
    // Effectively perform a BFS from each type def to see if
    // there is any cycle of type defs that directly reference each other
    // e.g., type A = B; type B = C; type C = a;
    // Note: other mutually recursive types are acceptable
    // e.g., type A = B; type B = { "a": A }
    for (name, ty_def) in type_defs {
        let mut cycle = vec![name.clone()];
        let mut ty_def = ty_def;
        while let PropertyType::Ref { name } = ty_def.property_type() {
            if cycle.contains(name) {
                cycle.push(name.clone());
                return Err(DeserializationError::type_definition_cycle(cycle));
            }
            match type_defs.get(name) {
                Some(tdef) => {
                    cycle.push(name.clone());
                    ty_def = tdef
                }
                _ => break,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::parser::json_parser::JsonParser;
    use cool_asserts::assert_matches;

    fn parse_property_type(json: &str) -> Result<PropertyType, DeserializationError> {
        let mut parser = JsonParser::new(json);
        let value = parser.get_value().expect("JSON should parse");
        property_type_from_json_value(&value)
    }

    #[test]
    fn test_property_type_simple_object() {
        let result = parse_property_type(
            r#"{"type": "object", "properties": {"name": {"type": "string"}}}"#,
        );
        assert_matches!(result, Ok(PropertyType::Object { .. }));
    }

    #[test]
    fn test_property_type_simple_array() {
        let result = parse_property_type(r#"{"type": "array", "items": {"type": "integer"}}"#);
        assert_matches!(
            result,
            Ok(PropertyType::Array { element_ty }) if matches!(*element_ty, PropertyType::Integer)
        );
    }

    #[test]
    fn test_property_type_primitive_type_array() {
        let result = parse_property_type(r#"{"type": ["null", "string"]}"#);
        assert_matches!(result, Ok(PropertyType::Union { types }) if types.len() == 2);
    }

    #[test]
    fn test_property_tuple() {
        // Tuple cases (prefixItems with items: false)
        let tuple_cases = vec![
            (
                // Empty tuple: empty prefixItems with items: false
                r#"{"type": "array", "prefixItems": [], "items": false}"#,
                PropertyType::Tuple { types: vec![] },
            ),
            (
                // Singleton tuple with a string
                r#"{"type": "array", "prefixItems": [{"type": "string"}], "items": false}"#,
                PropertyType::Tuple {
                    types: vec![PropertyType::String],
                },
            ),
            (
                // Tuple of integer and string
                r#"{"type": "array", "prefixItems": [{"type": "integer"}, {"type": "string"}], "items": false}"#,
                PropertyType::Tuple {
                    types: vec![PropertyType::Integer, PropertyType::String],
                },
            ),
            (
                // Tuple with null element, a valid tuple
                r#"{"type": "array", "prefixItems": [{"type": "null"}, {"type": "string"}], "items": false}"#,
                PropertyType::Tuple {
                    types: vec![PropertyType::Null, PropertyType::String],
                },
            ),
            (
                // Complex tuple type: tuple with nested object element
                r#"{"type": "array", "prefixItems": [{"type": "string"}, {"type": "object", "properties": {"x": {"type": "integer"}}}], "items": false}"#,
                PropertyType::Tuple {
                    types: vec![
                        PropertyType::String,
                        PropertyType::Object {
                            properties: vec![Property::new(
                                "x".into(),
                                false,
                                PropertyType::Integer,
                                None,
                            )],
                            additional_properties: None,
                        },
                    ],
                },
            ),
            (
                // Tuple with nested array element
                r#"{"type": "array", "prefixItems": [{"type": "array", "items": {"type": "boolean"}}], "items": false}"#,
                PropertyType::Tuple {
                    types: vec![PropertyType::Array {
                        element_ty: Box::new(PropertyType::Bool),
                    }],
                },
            ),
            (
                // A tuple with all types being the same; still not an array when we know items:false
                r#"{"type": "array", "prefixItems": [{"type": "integer"}, {"type": "integer"}, {"type": "integer"}], "items": false}"#,
                PropertyType::Tuple {
                    types: vec![
                        PropertyType::Integer,
                        PropertyType::Integer,
                        PropertyType::Integer,
                    ],
                },
            ),
            (
                // Tuple with enum element
                r#"{"type": "array", "prefixItems": [{"type": "string", "enum": ["a", "b"]}, {"type": "number"}], "items": false}"#,
                PropertyType::Tuple {
                    types: vec![
                        PropertyType::Enum {
                            variants: vec!["a".into(), "b".into()],
                        },
                        PropertyType::Number,
                    ],
                },
            ),
        ];

        // Non-tuple cases: test boundary bewteen tuples and arrays
        let non_tuple_cases = vec![
            (
                // prefixItems without items: false — not a closed tuple, treat as array, but type unknown
                r#"{"type": "array", "prefixItems": [{"type": "null"}, {"type": "string"}]}"#,
                PropertyType::Array {
                    element_ty: Box::new(PropertyType::Unknown),
                },
            ),
            (
                // prefixItems with items: true — open-ended, not a tuple, also unknown element type
                r#"{"type": "array", "prefixItems": [{"type": "integer"}], "items": true}"#,
                PropertyType::Array {
                    element_ty: Box::new(PropertyType::Unknown),
                },
            ),
            (
                // No prefixItems, just items — plain array
                r#"{"type": "array", "items": {"type": "string"}}"#,
                PropertyType::Array {
                    element_ty: Box::new(PropertyType::String),
                },
            ),
            (
                // prefixItems with items as a schema (additional items allowed with a type) — not a tuple
                r#"{"type": "array", "prefixItems": [{"type": "integer"}], "items": {"type": "string"}}"#,
                PropertyType::Array {
                    element_ty: Box::new(PropertyType::Unknown),
                },
            ),
            (
                // prefixItems and items are the same type — should collapse to array of that type
                r#"{"type": "array", "prefixItems": [{"type": "string"}, {"type": "string"}], "items": {"type": "string"}}"#,
                PropertyType::Array {
                    element_ty: Box::new(PropertyType::String),
                },
            ),
        ];

        for (json, expected) in tuple_cases.iter().chain(non_tuple_cases.iter()) {
            let result = parse_property_type(json).unwrap();
            assert_eq!(result, *expected, "Failed for input: {json}");
        }
    }

    #[test]
    fn test_property_type_string_with_enum() {
        let result = parse_property_type(r#"{"type": "string", "enum": ["a", "b", "c"]}"#);
        assert_matches!(result, Ok(PropertyType::Enum { variants }) if variants.len() == 3);
    }

    #[test]
    fn test_property_type_anyof_union() {
        let result = parse_property_type(r#"{"anyOf": [{"type": "string"}, {"type": "integer"}]}"#);
        assert_matches!(result, Ok(PropertyType::Union { types }) if types.len() == 2);
    }

    #[test]
    fn test_property_type_ref() {
        let result = parse_property_type(r##"{"$ref": "#/$defs/MyType"}"##);
        assert_matches!(result, Ok(PropertyType::Ref { name }) if name == "MyType");
    }

    #[test]
    fn test_union_type_array_with_nested_objects() {
        let json = r#"{
            "type": ["null", "object"],
            "properties": {
                "enabled": {
                    "type": ["null", "boolean"],
                    "description": "Whether the alert is currently active"
                },
                "groupByKeys": {
                    "type": ["null", "array"],
                    "items": { "type": "string" }
                },
                "phantomMode": {
                    "type": ["null", "boolean"]
                },
                "activeOn": {
                    "type": ["null", "object"],
                    "properties": {
                        "dayOfWeek": { "type": ["null", "array"], "items": {"type": "string"} },
                        "startTime": {
                            "type": ["null", "object"],
                            "properties": {
                                "hours": { "type": ["null", "integer"] },
                                "minutes": { "type": ["null", "integer"] }
                            }
                        }
                    }
                }
            }
        }"#;
        let mut parser = JsonParser::new(json);
        let value = parser.get_value().expect("JSON should parse");
        let result = property_type_from_json_value(&value);
        assert!(result.is_ok(), "Expected successful parse, got: {result:?}");
    }

    #[test]
    fn test_additional_properties_boolean_false() {
        let result = parse_property_type(
            r#"{"type": "object", "properties": {"x": {"type": "string"}}, "additionalProperties": false}"#,
        );
        assert_matches!(
            result,
            Ok(PropertyType::Object {
                additional_properties: None,
                ..
            })
        );
    }

    #[test]
    fn test_additional_properties_boolean_true() {
        let result = parse_property_type(
            r#"{"type": "object", "properties": {}, "additionalProperties": true}"#,
        );
        assert_matches!(
            result,
            Ok(PropertyType::Object {
                additional_properties: None,
                ..
            })
        );
    }

    #[test]
    fn test_additional_properties_valid_schema() {
        let result = parse_property_type(
            r#"{"type": "object", "properties": {}, "additionalProperties": {"type": "integer"}}"#,
        );
        assert_matches!(
            result,
            Ok(PropertyType::Object { additional_properties: Some(ty), .. }) if matches!(*ty, PropertyType::Integer)
        );
    }

    #[test]
    fn test_additional_properties_malformed_schema_errors() {
        let result = parse_property_type(
            r#"{"type": "object", "properties": {}, "additionalProperties": {"type": "bogus"}}"#,
        );
        assert_matches!(result, Err(_));
    }

    #[test]
    fn test_additional_properties_absent() {
        let result =
            parse_property_type(r#"{"type": "object", "properties": {"x": {"type": "string"}}}"#);
        assert_matches!(
            result,
            Ok(PropertyType::Object {
                additional_properties: None,
                ..
            })
        );
    }

    #[test]
    fn test_type_array_union_with_tuple() {
        // "type": ["null", "array"] with prefixItems should produce a Union containing a Tuple
        let result = parse_property_type(
            r#"{"type": ["null", "array"], "prefixItems": [{"type": "string"}, {"type": "integer"}], "items": false}"#,
        );
        assert_matches!(
            result,
            Ok(PropertyType::Union { types }) if types.len() == 2
                && matches!(types[0], PropertyType::Null)
                && matches!(types[1], PropertyType::Tuple { ref types } if types.len() == 2)
        );
    }
}
