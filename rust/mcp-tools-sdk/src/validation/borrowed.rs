// Copyright Cedar Contributors
// SPDX-License-Identifier: Apache-2.0

//! Validate a flat array directly on the immutable parsed input. Its eligible schema is
//! bounded, so recognizing it once per call never walks the data or an arbitrary definition
//! chain. All other schemas use the ordinary validator before any array element is visited.

use super::{description, AddrBuild, DeclaredObjectShape, Failure, SmolStr, TypeDefs, TypedValue};
use crate::data::scratch::Buffers;
use crate::data::Value;
use crate::description::PropertyType as Schema;
use crate::err::ValidationError;
use crate::parser::json_value::LocatedValue;
use std::collections::{HashMap, HashSet};
use std::ptr;

#[cfg(test)]
pub(super) mod tests;

type Def = description::PropertyTypeDef;
type Active = HashSet<(*const Def, *const LocatedValue), AddrBuild>;

fn parameter_schema(property: &description::Property) -> &Schema {
    property.property_type()
}

fn definition_schema(def: &Def) -> &Schema {
    def.property_type()
}

fn array_element(schema: &Schema) -> Option<&Schema> {
    match schema {
        Schema::Array { element_ty } => Some(element_ty),
        _ => None,
    }
}

fn singleton(schema: &Schema) -> Option<(&SmolStr, bool, &Schema)> {
    let Schema::Object {
        properties,
        additional_properties: None,
    } = schema
    else {
        return None;
    };
    let [field] = properties.as_slice() else {
        return None;
    };
    Some((&field.name, field.is_required(), field.property_type()))
}

#[inline]
fn visit(_schema: &Schema) {
    #[cfg(test)]
    super::visits::enter(_schema);
}

#[derive(Clone, Copy)]
enum Body<'s> {
    Scalar(&'s Schema),
    Object {
        schema: &'s Schema,
        name: &'s SmolStr,
        required: bool,
        field: &'s Schema,
    },
}

#[derive(Clone, Copy)]
struct Arm<'s> {
    body: Body<'s>,
    reference: Option<(&'s Schema, &'s SmolStr, &'s Def)>,
}

enum Items<'s> {
    Single(Arm<'s>),
    Union {
        schema: &'s Schema,
        arms: [Arm<'s>; 2],
        disjoint: bool,
    },
}

fn plain(schema: &Schema) -> bool {
    matches!(
        schema,
        Schema::Null
            | Schema::Bool
            | Schema::Integer
            | Schema::Float
            | Schema::Number
            | Schema::String
    )
}

impl<'s> Arm<'s> {
    fn recognize(schema: &'s Schema, defs: &'s TypeDefs) -> Option<Self> {
        let (node, reference) = match schema {
            Schema::Ref { name } => {
                let def = defs.get(name)?;
                (definition_schema(def), Some((schema, name, def)))
            }
            other => (other, None),
        };
        let body = if plain(node) {
            Body::Scalar(node)
        } else {
            let (name, required, field) = singleton(node)?;
            if !plain(field) {
                return None;
            }
            Body::Object {
                schema: node,
                name,
                required,
                field,
            }
        };
        Some(Self { body, reference })
    }

    fn node(self) -> &'s Schema {
        match self.body {
            Body::Scalar(s) | Body::Object { schema: s, .. } => s,
        }
    }

    fn accepts<'v>(self, raw: &'v LocatedValue, active: &mut Active) -> Result<(), Failure<'v>> {
        if let Some((reference, name, def)) = self.reference {
            visit(reference);
            if matches!(self.body, Body::Object { .. }) {
                // Keep the ordinary nonleaf reference guard. The identity belongs to the parsed
                // instance itself; this call holds the input and the merged definitions immutably.
                let pair = (ptr::from_ref(def), ptr::from_ref(raw));
                if !active.insert(pair) {
                    return Err(Failure::Recursive(name.clone()));
                }
                let result = self.accepts_body(raw);
                active.remove(&pair);
                return result;
            }
        }
        self.accepts_body(raw)
    }

    fn accepts_body<'v>(self, raw: &'v LocatedValue) -> Result<(), Failure<'v>> {
        visit(self.node());
        match self.body {
            Body::Scalar(schema) => accept_scalar(schema, raw),
            Body::Object {
                name,
                required,
                field,
                ..
            } => {
                let members = raw.get_object().ok_or(Failure::Type)?;
                if let Some(member) = members.get(name.as_str()) {
                    visit(field);
                    accept_scalar(field, member)?;
                    if members.len() == 1 {
                        return Ok(());
                    }
                } else if required {
                    return Err(Failure::MissingRequired(name.clone()));
                }
                if let Some(extra) = members
                    .keys()
                    .map(|k| k.as_str())
                    .filter(|key| *key != name.as_str())
                    .min()
                {
                    return Err(Failure::Unexpected(extra));
                }
                Ok(())
            }
        }
    }

    fn build<'v>(
        self,
        raw: &'v LocatedValue,
        buffers: &mut impl Buffers,
    ) -> Result<TypedValue, Failure<'v>> {
        if let Some((reference, _, _)) = self.reference {
            visit(reference);
        }
        visit(self.node());
        let value = match self.body {
            Body::Scalar(schema) => build_scalar(schema, raw).ok_or(Failure::Type)?,
            Body::Object { name, field, .. } => {
                let members = raw.get_object().ok_or(Failure::Type)?;
                let properties = if let Some(member) = members.get(name.as_str()) {
                    visit(field);
                    let value = build_scalar(field, member).ok_or(Failure::Type)?;
                    buffers.singleton(name.clone(), value)
                } else {
                    buffers.map(0)
                };
                TypedValue::Object {
                    properties,
                    additional_properties: buffers.map(0),
                    declared_shape: DeclaredObjectShape {
                        property_names: vec![name.clone()],
                        has_additional_properties: false,
                    },
                }
            }
        };
        Ok(match self.reference {
            Some((_, name, _)) => TypedValue::Ref {
                name: name.clone(),
                val: buffers.boxed(value),
            },
            None => value,
        })
    }
}

fn accept_scalar<'v>(schema: &Schema, raw: &'v LocatedValue) -> Result<(), Failure<'v>> {
    match schema {
        Schema::Null if raw.is_null() => Ok(()),
        Schema::Bool if raw.is_bool() => Ok(()),
        Schema::Number if raw.is_number() => Ok(()),
        Schema::String if raw.is_string() => Ok(()),
        Schema::Integer => {
            let token = raw.get_numeric_str().ok_or(Failure::Type)?;
            token
                .parse::<i64>()
                .map(|_| ())
                .map_err(|_| Failure::Integer(token))
        }
        Schema::Float => {
            let token = raw.get_numeric_str().ok_or(Failure::Type)?;
            if token.parse::<f64>().is_ok_and(f64::is_finite) {
                Ok(())
            } else {
                Err(Failure::Float(token))
            }
        }
        _ => Err(Failure::Type),
    }
}

fn build_scalar(schema: &Schema, raw: &LocatedValue) -> Option<TypedValue> {
    Some(match schema {
        Schema::Null if raw.is_null() => TypedValue::Null,
        Schema::Bool => TypedValue::Bool(raw.get_bool()?),
        Schema::Integer => TypedValue::Integer(raw.get_numeric_str()?.parse().ok()?),
        Schema::Float => TypedValue::Float(
            raw.get_numeric_str()?
                .parse::<f64>()
                .ok()
                .filter(|f| f.is_finite())?,
        ),
        Schema::Number if raw.is_number() => {
            let Value::Number(number) = Value::from(raw) else {
                return None;
            };
            TypedValue::Number(number)
        }
        Schema::String => TypedValue::String(raw.get_smolstr()?),
        _ => return None,
    })
}

impl<'s> Items<'s> {
    fn recognize(schema: &'s Schema, defs: &'s TypeDefs) -> Option<Self> {
        let Schema::Union { types } = schema else {
            return Some(Self::Single(Arm::recognize(schema, defs)?));
        };
        let [left, right] = types.as_slice() else {
            return None;
        };
        let left_arm = Arm::recognize(left, defs)?;
        let right_arm = Arm::recognize(right, defs)?;
        let disjoint = super::kind_bit(left_arm.node()) != super::kind_bit(right_arm.node());
        let arms = [left_arm, right_arm];
        // Only plain scalars may retry an overlapping kind. Other overlapping branches need the
        // ordinary walk's memo and remembered choices, including its oracle in test builds.
        if !disjoint && (!plain(left) || !plain(right)) {
            return None;
        }
        #[cfg(test)]
        for arm in &arms {
            if arm.reference.is_some() {
                super::visits::resolve_step();
            }
        }
        Some(Self::Union {
            schema,
            arms,
            disjoint,
        })
    }

    fn accepts<'v>(&self, raw: &'v LocatedValue, active: &mut Active) -> Result<(), Failure<'v>> {
        match self {
            Self::Single(arm) => arm.accepts(raw, active),
            Self::Union { schema, arms, .. } => {
                visit(schema);
                for arm in arms {
                    match arm.accepts(raw, active) {
                        ok @ Ok(()) | ok @ Err(Failure::Recursive(_)) => return ok,
                        Err(_) => (),
                    }
                }
                Err(Failure::Union)
            }
        }
    }

    fn build<'v>(
        &self,
        raw: &'v LocatedValue,
        buffers: &mut impl Buffers,
    ) -> Result<TypedValue, Failure<'v>> {
        let (schema, arms, disjoint) = match self {
            Self::Single(arm) => return arm.build(raw, buffers),
            Self::Union {
                schema,
                arms,
                disjoint,
            } => (schema, arms, *disjoint),
        };
        visit(schema);
        for (index, arm) in arms.iter().enumerate() {
            let node = arm.node();
            let matches = if disjoint {
                match arm.body {
                    Body::Object { .. } => raw.is_object(),
                    Body::Scalar(Schema::Null) => raw.is_null(),
                    Body::Scalar(Schema::Bool) => raw.is_bool(),
                    Body::Scalar(Schema::String) => raw.is_string(),
                    Body::Scalar(_) => raw.is_number(),
                }
            } else {
                accept_scalar(node, raw).is_ok()
            };
            if matches {
                let value = arm.build(raw, buffers)?;
                return Ok(TypedValue::Union {
                    index,
                    value: buffers.boxed(value),
                });
            }
            visit(arm.reference.map_or(node, |(reference, _, _)| reference));
        }
        Err(Failure::Union)
    }
}

pub(super) fn try_array(
    types: &description::Parameters,
    vals: &HashMap<SmolStr, LocatedValue>,
    defs: &TypeDefs,
    buffers: &mut impl Buffers,
) -> Option<Result<HashMap<SmolStr, TypedValue>, ValidationError>> {
    let [property] = types.properties.as_slice() else {
        return None;
    };
    if vals.len() != 1 {
        return None;
    }
    let items = vals.get(property.name())?.get_array()?;
    let root = parameter_schema(property);
    let (array, outer) = match root {
        Schema::Union { types } => {
            let [a, b] = types.as_slice() else {
                return None;
            };
            match (a, b) {
                (Schema::Null, array) => (array, Some((1, a))),
                (array, Schema::Null) => (array, Some((0, b))),
                _ => return None,
            }
        }
        direct => (direct, None),
    };
    let plan = Items::recognize(array_element(array)?, defs)?;
    Some(
        (|| {
            #[cfg(test)]
            super::visits::start_phase(1);
            if let Some((index, null)) = outer {
                visit(root);
                if index == 1 {
                    visit(null);
                }
            }
            visit(array);
            let mut active = Active::default();
            for item in items {
                #[cfg(test)]
                tests::visited_element();
                if let Err(error) = plan.accepts(item, &mut active) {
                    // The only remaining outer alternative, if any, is null and the value is an array.
                    if outer.is_some() && !matches!(error, Failure::Recursive(_)) {
                        if let Some((0, null)) = outer {
                            visit(null);
                        }
                        return Err(Failure::Union);
                    }
                    return Err(error);
                }
            }
            #[cfg(test)]
            super::visits::start_phase(2);
            if let Some((index, null)) = outer {
                visit(root);
                if index == 1 {
                    visit(null);
                }
            }
            visit(array);
            let mut typed = buffers.vector(items.len());
            for item in items {
                typed.push(plan.build(item, buffers)?);
            }
            let value = TypedValue::Array(typed);
            let value = match outer {
                Some((index, _)) => TypedValue::Union {
                    index,
                    value: buffers.boxed(value),
                },
                None => value,
            };
            Ok(buffers.singleton(property.name.clone(), value))
        })()
        .map_err(Failure::into_error),
    )
}
