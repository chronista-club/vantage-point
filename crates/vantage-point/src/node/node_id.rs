use uuid::Uuid;

pub const NODE_ID_PREFIX: &str = "nd_";

const BASE58_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

// Creo EntId は byte でなく hex の先頭 0 nibble ごとに 1 を前置するため、通常の base58 と区別する。
fn encode_base58_uuid(uuid: Uuid) -> String {
    let mut num = uuid.as_u128();
    if num == 0 {
        return (BASE58_ALPHABET[0] as char).to_string();
    }
    let mut body: Vec<u8> = Vec::with_capacity(22);
    while num > 0 {
        body.push(BASE58_ALPHABET[(num % 58) as usize]);
        num /= 58;
    }
    body.reverse();

    let hex = format!("{:032x}", uuid.as_u128());
    let leading = hex.bytes().take_while(|&c| c == b'0').count();
    let mut out = vec![BASE58_ALPHABET[0]; leading];
    out.extend_from_slice(&body);
    String::from_utf8(out).expect("base58 output is ASCII")
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct NodeId(String);

impl NodeId {
    pub fn generate() -> Self {
        Self(format!(
            "{NODE_ID_PREFIX}{}",
            encode_base58_uuid(Uuid::now_v7())
        ))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for NodeId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl std::fmt::Display for NodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_matches_creo_entid() {
        let uuid = Uuid::parse_str("019bdc73-aace-766c-8064-f43e2a8cfcd5").unwrap();
        assert_eq!(encode_base58_uuid(uuid), "1CXK2Q8WPAUUueD7jdRJCt");
    }

    #[test]
    fn generate_has_nd_prefix() {
        let id = NodeId::generate();
        assert!(
            id.as_str().starts_with(NODE_ID_PREFIX),
            "nd_ prefix が無い: {}",
            id
        );
        assert!(!id.is_empty());
    }

    #[test]
    fn generate_is_entid_shaped() {
        let id = NodeId::generate();
        let body = id.as_str().strip_prefix(NODE_ID_PREFIX).expect("prefix");
        assert!(
            body.starts_with('1'),
            "UUID v7 hex は `0..` 始まりなので本体は '1' 始まりのはず: {}",
            body
        );
        assert!(
            !body.contains(['0', 'O', 'I', 'l']),
            "base58 本体に紛らわしい文字が混入: {}",
            body
        );
    }

    #[test]
    fn generate_is_unique_across_calls() {
        let a = NodeId::generate();
        let b = NodeId::generate();
        assert_ne!(a, b, "generate は毎回新しい id を返す");
    }

    #[test]
    fn roundtrips_through_string_and_serde() {
        let id = NodeId::generate();
        let restored = NodeId::from(id.as_str().to_string());
        assert_eq!(id, restored);
        let json = serde_json::to_string(&id).unwrap();
        assert_eq!(json, format!("\"{}\"", id.as_str()));
        let de: NodeId = serde_json::from_str(&json).unwrap();
        assert_eq!(de, id);
    }
}
