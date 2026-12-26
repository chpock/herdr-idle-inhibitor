pub mod discovery;
pub mod protocol;

// Serde also accepts positional arrays for derived structs. Herdr uses named
// fields: ["t", "working"] cannot stand in for an agent object. Forward only
// maps, without buffering unrelated fields in a separate JSON tree.
struct Object<T>(T);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for Object<T> {
    fn deserialize<D: serde::Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
        use std::marker::PhantomData;

        struct NamedFields<T>(PhantomData<T>);
        impl<'de, T: serde::Deserialize<'de>> Visitor<'de> for NamedFields<T> {
            type Value = Object<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(Object)
            }
        }
        input.deserialize_map(NamedFields(PhantomData))
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod transport_tests;
