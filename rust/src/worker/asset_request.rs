use serde::Deserialize;
use serde::de::{self, MapAccess, SeqAccess, Visitor};
use serde_json::Value;
use std::fmt;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct AssetRequest {
    pub(super) v: Option<u64>,
    pub(super) id: Option<u64>,
    pub(super) build_id: Option<u64>,
    pub(super) phase: Option<u64>,
    pub(super) kind: Option<String>,
    op: String,
    asset: Option<String>,
    assets: Option<Vec<String>>,
    package: Option<String>,
    pattern: Option<String>,
    non_numeric_glob_id: Option<Box<Value>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum AssetOp<'a> {
    Read(Option<&'a str>),
    CanRead(Option<&'a str>),
    ResolveAssets(Option<&'a [String]>),
    FindAssets {
        package: Option<&'a str>,
        pattern: Option<&'a str>,
    },
    ListVisibleAssets(Option<&'a str>),
    Unknown(&'a str),
}

impl AssetRequest {
    pub(super) fn from_slice(payload: &[u8]) -> serde_json::Result<Self> {
        serde_json::from_slice(payload)
    }

    pub(super) fn from_value(value: &Value) -> Self {
        let number = |field| value.get(field).and_then(Value::as_u64);
        let string = |field| value.get(field).and_then(Value::as_str).map(str::to_owned);
        let id = number("id");
        let op = string("op").unwrap_or_default();
        // Filtered find_assets echoes the original JSON id, including malformed ids.
        let non_numeric_glob_id = if id.is_none() && op == "find_assets" {
            value
                .get("id")
                .filter(|id| !id.is_null())
                .map(|id| Box::new(id.clone()))
        } else {
            None
        };
        Self {
            v: number("v"),
            id,
            build_id: number("build_id"),
            phase: number("phase"),
            kind: string("kind"),
            op,
            asset: string("asset"),
            assets: value.get("assets").and_then(Value::as_array).map(|assets| {
                assets
                    .iter()
                    .map(|asset| asset.as_str().unwrap_or_default().to_owned())
                    .collect()
            }),
            package: string("package"),
            pattern: string("pattern"),
            non_numeric_glob_id,
        }
    }

    pub(super) fn operation(&self) -> AssetOp<'_> {
        match self.op.as_str() {
            "read" => AssetOp::Read(self.asset.as_deref()),
            "can_read" => AssetOp::CanRead(self.asset.as_deref()),
            "resolve_assets" => AssetOp::ResolveAssets(self.assets.as_deref()),
            "find_assets" => AssetOp::FindAssets {
                package: self.package.as_deref(),
                pattern: self.pattern.as_deref(),
            },
            "list_visible_assets" => AssetOp::ListVisibleAssets(self.package.as_deref()),
            op => AssetOp::Unknown(op),
        }
    }

    pub(super) fn filtered_glob_response_id(&self) -> Value {
        self.id.map_or_else(
            || {
                self.non_numeric_glob_id
                    .as_deref()
                    .cloned()
                    .unwrap_or_default()
            },
            Value::from,
        )
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Field {
    V,
    Type,
    Id,
    BuildId,
    Phase,
    Kind,
    Op,
    Asset,
    Assets,
    Package,
    Pattern,
    #[serde(other)]
    Extra,
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum MessageType {
    AssetRequest,
}

impl<'de> Deserialize<'de> for AssetRequest {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(AssetRequestVisitor)
    }
}

struct AssetRequestVisitor;

impl<'de> Visitor<'de> for AssetRequestVisitor {
    type Value = AssetRequest;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an asset request object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<AssetRequest, A::Error> {
        let mut v = None;
        let mut message_type: Option<MessageType> = None;
        let mut id = None;
        let mut build_id = None;
        let mut phase = None;
        let mut kind = None;
        let mut op = None;
        let mut asset = None;
        let mut assets = None;
        let mut package = None;
        let mut pattern = None;
        while let Some(field) = map.next_key()? {
            match field {
                Field::V => read_field(&mut map, &mut v, "v")?,
                Field::Type => read_field(&mut map, &mut message_type, "type")?,
                Field::Id => read_field(&mut map, &mut id, "id")?,
                Field::BuildId => read_field(&mut map, &mut build_id, "build_id")?,
                Field::Phase => read_field(&mut map, &mut phase, "phase")?,
                Field::Kind => read_field(&mut map, &mut kind, "kind")?,
                Field::Op => read_field(&mut map, &mut op, "op")?,
                Field::Asset => read_field(&mut map, &mut asset, "asset")?,
                Field::Assets => read_field(&mut map, &mut assets, "assets")?,
                Field::Package => read_field(&mut map, &mut package, "package")?,
                Field::Pattern => read_field(&mut map, &mut pattern, "pattern")?,
                Field::Extra => {
                    // Use the same JSON validation as the fallback, even for unused values.
                    map.next_value::<Value>()?;
                }
            }
        }
        Ok(AssetRequest {
            v: v.flatten(),
            id: id.flatten(),
            build_id: build_id.flatten(),
            phase: phase.flatten(),
            kind: kind.flatten(),
            op: op.flatten().unwrap_or_default(),
            asset: asset.flatten(),
            assets: assets.flatten().map(|assets: AssetList| assets.0),
            package: package.flatten(),
            pattern: pattern.flatten(),
            non_numeric_glob_id: None,
        })
    }
}

fn read_field<'de, A: MapAccess<'de>, T: Deserialize<'de>>(
    map: &mut A,
    field: &mut Option<T>,
    name: &'static str,
) -> Result<(), A::Error> {
    // Duplicate recognized keys need the last-wins semantics of the Value path.
    if field.is_some() {
        return Err(de::Error::duplicate_field(name));
    }
    *field = Some(map.next_value()?);
    Ok(())
}

struct AssetList(Vec<String>);

impl<'de> Deserialize<'de> for AssetList {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(AssetListVisitor)
    }
}

struct AssetListVisitor;

impl<'de> Visitor<'de> for AssetListVisitor {
    type Value = AssetList;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an asset list")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<AssetList, A::Error> {
        let mut assets = Vec::new();
        while let Some(asset) = seq.next_element_seed(AssetElement)? {
            assets.push(asset);
        }
        Ok(AssetList(assets))
    }
}

struct AssetElement;

impl<'de> de::DeserializeSeed<'de> for AssetElement {
    type Value = String;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<String, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for AssetElement {
    type Value = String;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an asset list element")
    }

    fn visit_str<E: de::Error>(self, asset: &str) -> Result<String, E> {
        Ok(asset.to_owned())
    }

    fn visit_unit<E: de::Error>(self) -> Result<String, E> {
        Ok(String::new())
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<String, E> {
        self.visit_unit()
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<String, E> {
        self.visit_unit()
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<String, E> {
        self.visit_unit()
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<String, E> {
        self.visit_unit()
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<String, A::Error> {
        Value::deserialize(de::value::SeqAccessDeserializer::new(seq))?;
        self.visit_unit()
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<String, A::Error> {
        Value::deserialize(de::value::MapAccessDeserializer::new(map))?;
        self.visit_unit()
    }
}
