//! Sorted JSON order for snapshot collections that stay `HashMap` / `HashSet`.
//!
//! Lookups stay O(1). `Snapshot::save` takes `&self`, so the order is applied
//! here, at the serde boundary, instead of rewriting the stored collections.
//! `serialize_with` leaves each field's `Deserialize` impl alone.

use serde::Serialize;
use serde::ser::{SerializeMap, Serializer};
use std::collections::{HashMap, HashSet};

/// Serialize a `HashSet<String>` as a JSON array in lexicographic order.
pub fn serialize_string_set<S>(set: &HashSet<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let mut items: Vec<&String> = set.iter().collect();
    items.sort();
    items.serialize(serializer)
}

/// Serialize a `HashMap<String, V>` as a JSON object with sorted keys.
///
/// Values keep their own order. Inner `Vec`s are discovery order, not hash order.
pub fn serialize_string_map<S, V>(
    map: &HashMap<String, V>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    V: Serialize,
{
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    let mut ser = serializer.serialize_map(Some(keys.len()))?;
    for key in keys {
        if let Some(value) = map.get(key) {
            ser.serialize_entry(key, value)?;
        }
    }
    ser.end()
}
