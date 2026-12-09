use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MessageType {
    AssetRequest,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
pub(super) struct AssetRequest {
    #[serde(default)]
    pub(super) v: Option<u64>,
    #[serde(default, rename = "type")]
    #[allow(dead_code)]
    message_type: Option<MessageType>,
    #[serde(default)]
    pub(super) id: Option<u64>,
    #[serde(default)]
    pub(super) build_id: Option<u64>,
    #[serde(default)]
    pub(super) phase: Option<u64>,
    #[serde(default)]
    pub(super) kind: Option<String>,
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    asset: Option<String>,
    #[serde(default)]
    assets: Option<Vec<String>>,
    #[serde(default)]
    package: Option<String>,
    #[serde(default)]
    pattern: Option<String>,
    #[serde(skip)]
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
        let op = string("op");
        // Filtered find_assets echoes the original JSON id, including malformed ids.
        let non_numeric_glob_id = if id.is_none() && op.as_deref() == Some("find_assets") {
            value
                .get("id")
                .filter(|id| !id.is_null())
                .map(|id| Box::new(id.clone()))
        } else {
            None
        };
        Self {
            v: number("v"),
            message_type: (value.get("type").and_then(Value::as_str) == Some("asset_request"))
                .then_some(MessageType::AssetRequest),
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
        match self.op.as_deref().unwrap_or("") {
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
