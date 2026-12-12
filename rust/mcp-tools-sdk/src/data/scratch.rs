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

use super::{TypedInput, TypedOutput, TypedValue};
use crate::validation::Workspace;
use smol_str::SmolStr;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::{fmt, mem, ptr};

type Map = HashMap<SmolStr, TypedValue>;

// Only the separately built diagnostic executable installs this callback. Numbers identify
// pool (1 vector, 2 map, 3 box), action (0 zero, 1 hit, 2 miss, 3 harvest), and the
// stored representative address and capacity.
#[cfg(scratch_diagnostics)]
#[doc(hidden)]
pub mod scratch_diagnostics {
    use std::cell::Cell;
    type Observer = fn(u8, u8, usize, usize);
    thread_local! { static EVENTS: Cell<Option<Observer>> = const { Cell::new(None) }; }
    pub fn set_observer(observer: Option<Observer>) {
        EVENTS.set(observer);
    }
    pub(crate) fn emit(kind: u8, action: u8, key: usize, capacity: usize) {
        if let Some(observer) = EVENTS.get() {
            observer(kind, action, key, capacity);
        }
    }
}

/// Reusable storage for the owned results returned by a server's `validate_input_with`
/// and `validate_output_with` methods. Give one scratch to each worker.
///
/// A call can keep its result for as long as it wants. Returning a result to this scratch
/// makes its empty containers available to the next validation. Each recycle replaces the
/// inventory with the most recently returned tree's containers and removes capacity buckets
/// absent from that tree. The outer bucket index keeps its capacity across calls. Once a
/// validation has reached a tool's parameters, so do the traversal stack, the memo, union and
/// cycle tables and two buffers, empty between calls. Dropping the scratch releases its storage.
#[derive(Default)]
pub struct ValidationScratch {
    vectors: Buckets<Vec<TypedValue>>,
    maps: Buckets<Map>,
    // These boxes are the actual heap allocations returned by the API.
    #[expect(clippy::vec_box, reason = "Each entry owns a reusable returned box.")]
    boxes: Vec<Box<TypedValue>>,
    // None, or the one workspace, made at first use: the general route's tables and buffers and
    // the recycle traversal's stack.
    work: Vec<Workspace>,
}

/// The output pools of a scratch, borrowed apart from its workspace.
pub(crate) struct Pools<'a> {
    vectors: &'a mut Buckets<Vec<TypedValue>>,
    maps: &'a mut Buckets<Map>,
    #[expect(clippy::vec_box, reason = "Each entry owns a reusable returned box.")]
    boxes: &'a mut Vec<Box<TypedValue>>,
}

/// One public scratch validation's hold on its scratch. Starting it empties the workspace's
/// tables before the call looks anything up; dropping it empties them again, on every exit,
/// unwinding included.
pub(crate) struct Session<'a> {
    scratch: &'a mut ValidationScratch,
}

impl Session<'_> {
    /// The output pools and the workspace, borrowed apart.
    pub(crate) fn parts(&mut self) -> (Pools<'_>, &mut Vec<Workspace>) {
        let ValidationScratch {
            vectors,
            maps,
            boxes,
            work,
        } = &mut *self.scratch;
        (
            Pools {
                vectors,
                maps,
                boxes,
            },
            work,
        )
    }
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        #[cfg(test)]
        crate::validation::scratch_tests::leaving(self.scratch.work.first_mut());
        if let Some(work) = self.scratch.work.first_mut() {
            work.cleanup();
        }
    }
}

impl fmt::Debug for ValidationScratch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidationScratch")
            .field("vectors", &self.vectors.len())
            .field("maps", &self.maps.len())
            .field("boxes", &self.boxes.len())
            .finish()
    }
}

struct Bucket<T> {
    capacity: usize,
    keyed: Vec<(usize, T)>,
    // The first possible nonempty bucket at or above this one, or the end sentinel.
    next: usize,
}

struct Buckets<T>(Vec<Bucket<T>>);

impl<T> Default for Buckets<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Buckets<T> {
    fn len(&self) -> usize {
        self.0.iter().map(|b| b.keyed.len()).sum()
    }

    fn clear(&mut self) {
        for bucket in &mut self.0 {
            bucket.keyed.clear();
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "The index is found or inserted in this vector."
    )]
    fn put(&mut self, capacity: usize, address: usize, value: T) {
        if capacity == 0 {
            return;
        }
        let index = self
            .0
            .binary_search_by_key(&capacity, |b| b.capacity)
            .unwrap_or_else(|i| {
                self.0.insert(
                    i,
                    Bucket {
                        capacity,
                        keyed: Vec::new(),
                        next: i,
                    },
                );
                i
            });
        self.0[index].keyed.push((address, value));
    }

    fn finish(&mut self) {
        self.0.retain(|bucket| !bucket.keyed.is_empty());
        for (i, bucket) in self.0.iter_mut().enumerate() {
            // Sorting unique addresses in reverse lets pop() return the lowest address.
            bucket
                .keyed
                .sort_unstable_by_key(|(address, _)| Reverse(*address));
            bucket.next = i;
        }
    }

    // Removing a capacity from the available set links it to its successor. Path halving
    // skips depleted buckets until the next harvest rebuilds the links.
    #[expect(
        clippy::indexing_slicing,
        reason = "Successors are bucket indices or the end sentinel."
    )]
    fn available(&mut self, mut i: usize) -> usize {
        while i < self.0.len() && i != self.0[i].next {
            let next = self.0[i].next;
            let successor = self.0.get(next).map_or(next, |bucket| bucket.next);
            self.0[i].next = successor;
            i = successor;
        }
        i
    }

    fn take(&mut self, requested: usize) -> Option<(usize, T)> {
        let start = self.0.partition_point(|bucket| bucket.capacity < requested);
        let index = self.available(start);
        let bucket = self.0.get_mut(index)?;
        let value = bucket.keyed.pop();
        if bucket.keyed.is_empty() {
            bucket.next = index + 1;
        }
        value
    }
}

impl ValidationScratch {
    /// Return an owned input result's container storage to this worker.
    pub fn recycle(&mut self, input: TypedInput) {
        self.harvest(input.args);
    }

    /// Return an owned output result's container storage to this worker.
    pub fn recycle_output(&mut self, output: TypedOutput) {
        self.harvest(output.results);
    }

    /// Start one public scratch validation: empty the workspace's tables, which a caught
    /// interruption elsewhere could have left behind, and hold the scratch until the call ends.
    pub(crate) fn session(&mut self) -> Session<'_> {
        if let Some(work) = self.work.first_mut() {
            work.cleanup();
        }
        #[cfg(test)]
        crate::validation::scratch_tests::entered(self.work.first());
        Session { scratch: self }
    }

    /// The output pools, borrowed apart from the workspace.
    #[cfg(test)]
    fn pools(&mut self) -> Pools<'_> {
        Pools {
            vectors: &mut self.vectors,
            maps: &mut self.maps,
            boxes: &mut self.boxes,
        }
    }

    /// The workspace, if it was made.
    #[cfg(test)]
    pub(crate) fn workspace_for_tests(&self) -> Option<&Workspace> {
        self.work.first()
    }

    fn harvest(&mut self, root: Map) {
        let Self {
            vectors,
            maps,
            boxes,
            work,
        } = self;
        vectors.clear();
        maps.clear();
        boxes.clear();
        // A scratch with no validation that reached a tool's parameters has no workspace yet; the
        // first such validation makes one. Until then a recycle walks with a stack of its own, so
        // that no recycle can build a workspace in its frame.
        let mut unkept = Vec::new();
        let pending = match work.first_mut() {
            Some(kept) => kept.pending(),
            None => &mut unkept,
        };
        drain_map(pending, maps, root);
        let mut leaves = 0;
        while let Some(value) = pending.pop() {
            let siblings = pending.len();
            match value {
                TypedValue::Array(mut items) | TypedValue::Tuple(mut items) => {
                    let address = items.as_ptr().addr();
                    #[cfg(scratch_diagnostics)]
                    scratch_diagnostics::emit(1, 3, address, items.capacity());
                    pending.append(&mut items);
                    vectors.put(items.capacity(), address, items);
                }
                TypedValue::Object {
                    properties,
                    additional_properties,
                    ..
                } => {
                    drain_map(pending, maps, properties);
                    drain_map(pending, maps, additional_properties);
                }
                TypedValue::Union {
                    value: mut child, ..
                }
                | TypedValue::Ref { val: mut child, .. } => {
                    #[cfg(scratch_diagnostics)]
                    scratch_diagnostics::emit(3, 3, ptr::from_ref(&*child).addr(), 1);
                    pending.push(mem::replace(&mut *child, TypedValue::Null));
                    boxes.push(child);
                }
                // Scalars and the owned raw value in Unknown release their contents normally.
                _ => {}
            }
            if pending.len() == siblings {
                leaves += 1;
            }
        }
        // Any traversal order fits one pending slot per leaf. The map's randomized
        // iteration order can otherwise increase the high-water mark on a later recycle.
        pending.reserve(leaves);
        vectors.finish();
        maps.finish();
        boxes.sort_unstable_by_key(|b| Reverse(ptr::from_ref(&**b).addr()));
        #[cfg(scratch_diagnostics)]
        {
            // 4: retained workspace, by component. The bucket index retains its high-water capacity.
            let indices = vectors.0.capacity() * size_of::<Bucket<Vec<TypedValue>>>()
                + maps.0.capacity() * size_of::<Bucket<Map>>();
            let vector_bytes: usize = vectors
                .0
                .iter()
                .map(|b| b.keyed.capacity() * size_of::<(usize, Vec<TypedValue>)>())
                .sum();
            let map_bytes: usize = maps
                .0
                .iter()
                .map(|b| b.keyed.capacity() * size_of::<(usize, Map)>())
                .sum();
            for (component, bytes) in [
                indices,
                vector_bytes,
                map_bytes,
                boxes.capacity() * size_of::<Box<TypedValue>>(),
                pending.capacity() * size_of::<TypedValue>(),
            ]
            .into_iter()
            .enumerate()
            {
                scratch_diagnostics::emit(4, 3, component, bytes);
            }
        }
    }
}

fn drain_map(pending: &mut Vec<TypedValue>, maps: &mut Buckets<Map>, mut map: Map) {
    let key = if let Some(first) = map.keys().next() {
        let key = ptr::from_ref(first).addr();
        pending.extend(map.drain().map(|(_, child)| child));
        key
    } else if map.capacity() > 0 {
        // The allocated table has room for this inline key. Capture a slot address
        // before clearing it so empty and populated maps participate in the same order.
        let entry = map.entry(SmolStr::default()).insert_entry(TypedValue::Null);
        let key = ptr::from_ref(entry.key()).addr();
        map.clear();
        key
    } else {
        return;
    };
    #[cfg(scratch_diagnostics)]
    scratch_diagnostics::emit(2, 3, key, map.capacity());
    maps.put(map.capacity(), key, map);
}

/// Sources are monomorphized: ordinary validation retains its existing constructors
/// and leaves no scratch pointer in the per-call walk.
pub(crate) trait Buffers {
    const REUSES: bool;
    fn vector(&mut self, capacity: usize) -> Vec<TypedValue>;
    fn map(&mut self, capacity: usize) -> Map;
    fn boxed(&mut self, child: TypedValue) -> Box<TypedValue>;
    fn singleton(&mut self, key: SmolStr, value: TypedValue) -> Map;
    fn prepare_root(&mut self, map: &mut Map, distinct: usize);
}

pub(crate) struct Ordinary;

impl Buffers for Ordinary {
    const REUSES: bool = false;
    fn vector(&mut self, capacity: usize) -> Vec<TypedValue> {
        Vec::with_capacity(capacity)
    }
    fn map(&mut self, capacity: usize) -> Map {
        Map::with_capacity(capacity)
    }
    fn boxed(&mut self, child: TypedValue) -> Box<TypedValue> {
        Box::new(child)
    }
    #[inline(never)]
    fn singleton(&mut self, key: SmolStr, value: TypedValue) -> Map {
        Map::from([(key, value)])
    }
    fn prepare_root(&mut self, _map: &mut Map, _distinct: usize) {}
}
impl Buffers for Pools<'_> {
    const REUSES: bool = true;
    #[inline(never)]
    fn vector(&mut self, capacity: usize) -> Vec<TypedValue> {
        if capacity == 0 {
            #[cfg(scratch_diagnostics)]
            scratch_diagnostics::emit(1, 0, 0, 0);
            return Vec::new();
        }
        if let Some((_address, items)) = self.vectors.take(capacity) {
            #[cfg(scratch_diagnostics)]
            scratch_diagnostics::emit(1, 1, items.as_ptr().addr(), items.capacity());
            items
        } else {
            let items = Vec::<TypedValue>::with_capacity(capacity);
            #[cfg(scratch_diagnostics)]
            scratch_diagnostics::emit(1, 2, items.as_ptr().addr(), items.capacity());
            items
        }
    }
    #[inline(never)]
    fn map(&mut self, capacity: usize) -> Map {
        if capacity == 0 {
            #[cfg(scratch_diagnostics)]
            scratch_diagnostics::emit(2, 0, 0, 0);
            return Map::new();
        }
        if let Some((_address, map)) = self.maps.take(capacity) {
            #[cfg(scratch_diagnostics)]
            scratch_diagnostics::emit(2, 1, _address, map.capacity());
            map
        } else {
            let map = Map::with_capacity(capacity);
            #[cfg(scratch_diagnostics)]
            scratch_diagnostics::emit(2, 2, 0, map.capacity());
            map
        }
    }
    #[inline(never)]
    fn boxed(&mut self, child: TypedValue) -> Box<TypedValue> {
        if let Some(mut slot) = self.boxes.pop() {
            #[cfg(scratch_diagnostics)]
            scratch_diagnostics::emit(3, 1, ptr::from_ref(&*slot).addr(), 1);
            *slot = child;
            slot
        } else {
            let slot = Box::new(child);
            #[cfg(scratch_diagnostics)]
            scratch_diagnostics::emit(3, 2, ptr::from_ref(&*slot).addr(), 1);
            slot
        }
    }
    #[inline(never)]
    fn singleton(&mut self, key: SmolStr, value: TypedValue) -> Map {
        let mut map = self.map(1);
        map.insert(key, value);
        map
    }
    fn prepare_root(&mut self, map: &mut Map, distinct: usize) {
        *map = self.map(distinct);
    }
}

#[cfg(test)]
impl ValidationScratch {
    /// The workspace vector's length and capacity.
    pub(crate) fn work_vector_for_tests(&self) -> (usize, usize) {
        (self.work.len(), self.work.capacity())
    }

    /// The workspace, made if needed, to seed its tables in tests.
    pub(crate) fn workspace_mut_for_tests(&mut self) -> &mut Workspace {
        crate::validation::workspace(&mut self.work)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{Input, Output};
    use crate::description::ServerDescription;

    fn root(value: TypedValue) -> TypedInput {
        TypedInput {
            name: "tool".into(),
            args: Map::from([("arg".into(), value)]),
        }
    }

    fn input(args: &str) -> Input {
        Input::from_json_str(&format!(r#"{{"params":{{"tool":"tool","args":{args}}}}}"#)).unwrap()
    }

    #[test]
    fn lowest_sufficient_bucket_then_lowest_address() {
        let mut pools = Buckets::default();
        for (capacity, key, label) in [
            (8, 21, "first"),
            (4, 12, "twelve"),
            (8, 14, "fourteen"),
            (8, 37, "second"),
            (4, 11, "eleven"),
            (1, 3, "three"),
        ] {
            pools.put(capacity, key, label);
        }
        pools.finish();
        for (size, expected) in [
            (5, "fourteen"),
            (3, "eleven"),
            (3, "twelve"),
            (2, "first"),
            (4, "second"),
            (1, "three"),
        ] {
            assert_eq!(pools.take(size).map(|(_, v)| v), Some(expected));
        }
        assert!(pools.take(1).is_none());
    }

    #[test]
    fn allocated_empty_map_has_a_reusable_address_and_no_placeholder() {
        assert!(!SmolStr::default().is_heap_allocated());
        let mut pending = Vec::new();
        let mut maps = Buckets::default();
        drain_map(&mut pending, &mut maps, Map::new());
        assert!(maps.0.is_empty());
        let map = Map::with_capacity(1);
        let capacity = map.capacity();
        drain_map(&mut pending, &mut maps, map);
        maps.finish();
        let (address, mut map) = maps.take(1).unwrap();
        assert!(map.is_empty());
        assert_eq!(map.capacity(), capacity);
        let entry = map.entry(SmolStr::default()).insert_entry(TypedValue::Null);
        assert_eq!(ptr::from_ref(entry.key()).addr(), address);
        assert!(pending.is_empty());
    }

    #[test]
    fn capacity_index_contains_only_the_latest_harvest() {
        let mut scratch = ValidationScratch::default();
        for capacity in 1..=500 {
            scratch.recycle(root(TypedValue::Array(Vec::with_capacity(capacity))));
        }
        scratch.recycle(root(TypedValue::Array(Vec::with_capacity(1))));
        assert_eq!(scratch.vectors.0.len(), 1);
        assert_eq!(scratch.vectors.0.first().unwrap().capacity, 1);
        assert_eq!(scratch.maps.0.len(), 1);
        scratch.recycle(TypedInput {
            name: "tool".into(),
            args: Map::new(),
        });
        assert!(scratch.vectors.0.is_empty());
        assert!(scratch.maps.0.is_empty());
    }

    #[test]
    fn recycled_boxes_are_handed_out_by_address() {
        let mut boxes: Vec<_> = (0..8).map(|_| Box::new(TypedValue::Null)).collect();
        boxes.sort_unstable_by_key(|b| ptr::from_ref(&**b).addr());
        let expected: Vec<_> = boxes.iter().map(|b| ptr::from_ref(&**b).addr()).collect();
        // The harvest pops the array's back first. This reversal makes unsorted
        // handout descending for every allocator layout.
        let values = boxes
            .into_iter()
            .rev()
            .map(|value| TypedValue::Union { index: 0, value })
            .collect();
        let mut scratch = ValidationScratch::default();
        scratch.recycle(root(TypedValue::Array(values)));
        let obtained: Vec<_> = (0..expected.len())
            .map(|_| scratch.pools().boxed(TypedValue::Null))
            .collect();
        assert_eq!(
            obtained
                .iter()
                .map(|b| ptr::from_ref(&**b).addr())
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn recycles_additional_property_maps_and_their_children() {
        let child = Box::new(TypedValue::Integer(7));
        let box_address = ptr::from_ref(&*child).addr();
        let mut additional = Map::with_capacity(16);
        additional.insert(
            "child".into(),
            TypedValue::Ref {
                name: "N".into(),
                val: child,
            },
        );
        let capacity = additional.capacity();
        let address = ptr::from_ref(additional.keys().next().unwrap()).addr();
        let value = TypedValue::Object {
            properties: Map::new(),
            additional_properties: additional,
            declared_shape: crate::data::DeclaredObjectShape {
                property_names: vec![],
                has_additional_properties: true,
            },
        };
        let mut scratch = ValidationScratch::default();
        scratch.recycle(root(value));
        let (observed, map) = scratch.maps.take(capacity).unwrap();
        assert_eq!(observed, address);
        assert!(map.is_empty());
        assert_eq!(scratch.boxes.len(), 1);
        assert_eq!(
            ptr::from_ref(&*scratch.boxes.pop().unwrap()).addr(),
            box_address
        );
    }

    #[test]
    fn recycled_allocated_empty_map_has_no_placeholder_on_the_server_path() {
        let server = ServerDescription::from_json_str(r#"{"name":"tool","inputSchema":{"type":"object","properties":{"arg":{"type":"object","properties":{"a":{"type":"integer"}},"additionalProperties":{"type":"integer"}}}}}"#).unwrap();
        let call = input(r#"{"arg":{"extra":7}}"#);
        let mut scratch = ValidationScratch::default();
        for _ in 0..3 {
            let typed = server.validate_input_with(&call, &mut scratch).unwrap();
            let Some(TypedValue::Object {
                properties,
                additional_properties,
                ..
            }) = typed.get_arg("arg")
            else {
                panic!()
            };
            assert!(properties.is_empty());
            assert!(properties.capacity() > 0);
            assert_eq!(additional_properties.len(), 1);
            assert!(matches!(
                additional_properties.get("extra"),
                Some(TypedValue::Integer(7))
            ));
            assert_eq!(typed.get_args().count(), 1);
            scratch.recycle(typed);
        }
    }

    #[test]
    fn inventories_replace_and_keep_no_values() {
        fn assert_send<T: Send>() {}
        assert_send::<ValidationScratch>();
        let mut scratch = ValidationScratch::default();
        let mut a = Vec::with_capacity(32);
        a.push(TypedValue::Union {
            index: 2,
            value: Box::new(TypedValue::String("private".into())),
        });
        let first = root(TypedValue::Tuple(a));
        let second = first.clone();
        scratch.recycle(second);
        scratch.recycle(first);
        assert_eq!(
            (
                scratch.vectors.len(),
                scratch.maps.len(),
                scratch.boxes.len()
            ),
            (1, 1, 1)
        );
        assert_eq!(
            format!("{scratch:?}"),
            "ValidationScratch { vectors: 1, maps: 1, boxes: 1 }"
        );
        assert_eq!(scratch.pools().map(0).capacity(), 0);
        assert_eq!(scratch.pools().vector(0).capacity(), 0);
        assert!(scratch.pools().vector(32).is_empty());
        assert!(scratch.pools().map(1).is_empty());
        assert!(matches!(
            scratch.boxes.pop().as_deref(),
            Some(TypedValue::Null)
        ));
        scratch.recycle(root(TypedValue::Null));
        assert_eq!(
            (
                scratch.vectors.len(),
                scratch.maps.len(),
                scratch.boxes.len()
            ),
            (0, 1, 0)
        );
    }

    #[test]
    fn owned_read_recycle_and_destroy_on_small_stack() {
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(|| {
                let mut tree = TypedValue::Null;
                for _ in 0..50_000 {
                    tree = TypedValue::Ref {
                        name: "N".into(),
                        val: Box::new(tree),
                    };
                }
                let mut read = &tree;
                let mut depth = 0;
                while let TypedValue::Ref { val, .. } = read {
                    read = val;
                    depth += 1;
                }
                assert_eq!(depth, 50_000);
                let mut scratch = ValidationScratch::default();
                scratch.recycle(root(tree));
                assert_eq!(scratch.boxes.len(), depth);
                drop(scratch);
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn server_input_output_shapes_errors_and_independent_workers() {
        let schema = r#"{"type":"object","properties":{"empty":{"type":"object","properties":{}},"record":{"type":"object","properties":{"n":{"type":"integer"}}},"tags":{"type":"object","additionalProperties":{"type":"boolean"}},"raw":{}},"required":["record"]}"#;
        let server = ServerDescription::from_json_str(&format!(
            r#"{{"name":"tool","inputSchema":{schema},"outputSchema":{schema}}}"#
        ))
        .unwrap();
        let args = r#"{"empty":{},"record":{"n":321},"tags":{"x":true},"raw":[{"a":[1,2]}]}"#;
        let good = input(args);
        let out = Output::from_json_str(&format!(r#"{{"result":{{"structuredContent":{args}}}}}"#))
            .unwrap();
        let check = |key: &str, val: &TypedValue| {
            if key == "raw" {
                assert!(matches!(val, TypedValue::Unknown(_)));
                return;
            }
            let TypedValue::Object {
                properties,
                additional_properties,
                declared_shape,
            } = val
            else {
                panic!()
            };
            assert_eq!(declared_shape.properties_empty(), key != "record");
            assert_eq!(declared_shape.has_additional_properties, key == "tags");
            match key {
                "empty" => assert!(properties.is_empty() && additional_properties.is_empty()),
                "record" => assert!(matches!(
                    properties.get("n"),
                    Some(TypedValue::Integer(321))
                )),
                "tags" => assert!(matches!(
                    additional_properties.get("x"),
                    Some(TypedValue::Bool(true))
                )),
                _ => panic!(),
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let mut scratch = ValidationScratch::default();
                    let held = server.validate_input_with(&good, &mut scratch).unwrap();
                    for _ in 0..3 {
                        let result = server.validate_input_with(&good, &mut scratch).unwrap();
                        for (name, value) in result.get_args() {
                            check(name, value);
                        }
                        scratch.recycle(result);
                        for bad in [
                            input("{}"),
                            input(r#"{"record":{"n":false}}"#),
                            input(r#"{"record":{},"z":1}"#),
                        ] {
                            assert_eq!(
                                format!(
                                    "{:?}",
                                    server.validate_input_with(&bad, &mut scratch).unwrap_err()
                                ),
                                format!("{:?}", server.validate_input(&bad).unwrap_err())
                            );
                        }
                        let result = server
                            .validate_output_with("tool", &out, &mut scratch)
                            .unwrap();
                        for (name, value) in result.get_results() {
                            check(name, value);
                        }
                        scratch.recycle_output(result);
                    }
                    drop(scratch);
                    for (name, value) in held.get_args() {
                        check(name, value);
                    }
                });
            }
        });
    }
}
