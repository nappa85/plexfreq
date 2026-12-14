use crate::{model::Item, plex::advertised_path, Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;

#[derive(
    Clone,
    Copy,
    Deserialize,
    Serialize,
    Debug,
    PartialEq,
    strum::Display,
    strum::EnumString,
    strum::IntoStaticStr,
    strum::EnumIter,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum RadioKind {
    Artist,
    Album,
    Track,
}

impl RadioKind {
    /// The metadata type of the radio's seed item.
    pub fn item_kind(self) -> crate::model::ItemKind {
        match self {
            Self::Artist => crate::model::ItemKind::Artist,
            Self::Album => crate::model::ItemKind::Album,
            Self::Track => crate::model::ItemKind::Track,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub enum Source {
    Station {
        queue_id: u64,
    },
    Sonic {
        seed: Box<Item>,
        recent: Vec<String>,
    },
    /// A client-side radio fed by the server's instant mix of a seed: each
    /// refill asks the mix again and appends the tracks not queued yet. A mix
    /// that returns nothing new (a server whose mix is stable per seed) is
    /// asked again for queued tracks as seeds, remembered in `used`.
    /// Added after the others, so queues saved with them load unchanged;
    /// `used` defaults to empty for queues saved before it existed.
    Mix {
        seed: String,
        kind: RadioKind,
        #[serde(default)]
        used: Vec<String>,
    },
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Radio {
    pub kind: RadioKind,
    pub title: String,
    pub source: Source,
    /// Radios saved without it get a fresh instance.
    #[serde(default = "Refill::new")]
    pub refill: Refill,
}

/// Replenishment owed to a radio by moves that did not wait for it.
#[derive(Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, Debug)]
pub struct Refill {
    /// Refills owed (at most [`Refill::MAX_PENDING`]).
    pub pending: u8,
    /// Random per radio instance: a restarted radio with the same seed or
    /// station id is a different instance.
    pub instance: u64,
    /// Advanced by every append, so a result fetched for an older state of
    /// the source is recognised as stale.
    pub version: u64,
}

impl Refill {
    pub const MAX_PENDING: u8 = 12;
    pub fn new() -> Self {
        Self {
            pending: 0,
            instance: rand::random(),
            version: 0,
        }
    }
    pub(crate) fn owe(&mut self) {
        self.pending = self.pending.saturating_add(1).min(Self::MAX_PENDING);
    }
    /// An append happened: it pays one owed refill.
    pub(crate) fn paid(&mut self) {
        self.pending = self.pending.saturating_sub(1);
        self.version = self.version.wrapping_add(1);
    }
}

impl Radio {
    pub fn new(kind: RadioKind, title: String, source: Source) -> Self {
        Self {
            kind,
            title,
            source,
            refill: Refill::new(),
        }
    }
    pub fn summary(&self) -> Value {
        serde_json::json!({"kind":self.kind,"title":self.title,"source":match self.source { Source::Station{..} => "station", Source::Sonic{..} => "sonic", Source::Mix{..} => "mix" }})
    }
}

// Plex JSON may represent the optional Stations child as an array directly,
// or as an object containing a named child array (the XML API calls it Playlist).
pub fn station_key(item: &Item, base: &Url) -> Result<Option<String>> {
    // `container` is true for wrapper objects ({"size":1,"Metadata":[...]},
    // {"key":"/x","Playlist":[...]}): an outer wrapper may carry an unrelated
    // "key" while the real stations live in its child arrays. Array elements
    // are station entries whose own key wins over any nested child (Image,
    // Genre...) that happens to carry a "key" too.
    fn find(value: &Value, container: bool) -> Option<&str> {
        match value {
            Value::Array(items) => items.iter().find_map(|entry| find(entry, false)),
            Value::Object(fields) => {
                let own = || fields.get("key").and_then(Value::as_str);
                let nested = || fields.values().find_map(|child| find(child, true));
                if container {
                    nested().or_else(own)
                } else {
                    own().or_else(nested)
                }
            }
            _ => None,
        }
    }
    let Some(key) = find(&item.stations, true) else {
        return Ok(None);
    };
    // An empty key means "no station", not a protocol error: fall back to
    // sonic radio instead of failing the whole request.
    if key.is_empty() {
        return Ok(None);
    }
    advertised_path(base, key)?;
    Ok(Some(key.to_owned()))
}

pub fn station_uri(machine_identifier: &str, key: &str) -> Result<String> {
    if machine_identifier.is_empty()
        || !machine_identifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err(Error::ProtocolAt("radio server identity"));
    }
    // Reuse the advertised-key rules (including legitimate station queries).
    let base = Url::parse("https://station.invalid/")?;
    advertised_path(&base, key)?;
    Ok(format!(
        "server://{machine_identifier}/com.plexapp.plugins.library{key}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn radio_kind_strum_and_serde_spellings_agree() {
        use strum::IntoEnumIterator;
        for kind in RadioKind::iter() {
            let name = kind.to_string();
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(name));
            assert_eq!(
                serde_json::from_value::<RadioKind>(json!(name)).unwrap(),
                kind
            );
            assert_eq!(name.parse::<RadioKind>().unwrap(), kind);
            assert_eq!(kind.item_kind().as_str(), name);
        }
    }

    #[test]
    fn owing_from_a_corrupt_pending_count_does_not_overflow() {
        let mut refill = Refill {
            pending: u8::MAX,
            instance: 0,
            version: 0,
        };
        refill.owe();
        assert_eq!(refill.pending, Refill::MAX_PENDING);
    }

    #[test]
    fn advertised_station_shapes_preserve_query_and_reject_external_keys() {
        let base = Url::parse("https://music.example/").unwrap();
        let key = "/library/metadata/42/station/example?type=10";
        for stations in [json!([{"key":key}]), json!({"Playlist":[{"key":key}]})] {
            let item = Item {
                stations,
                ..Default::default()
            };
            assert_eq!(station_key(&item, &base).unwrap().as_deref(), Some(key));
        }
        assert!(station_key(&Item::default(), &base).unwrap().is_none());
        let external = Item {
            stations: json!([{"key":"//evil.example/station"}]),
            ..Default::default()
        };
        assert!(station_key(&external, &base).is_err());
        assert_eq!(
            station_uri("server-123", key).unwrap(),
            format!("server://server-123/com.plexapp.plugins.library{key}")
        );
        assert!(station_uri("server/another", key).is_err());
    }

    #[test]
    fn station_entry_key_wins_over_nested_children() {
        let base = Url::parse("https://music.example/").unwrap();
        let key = "/library/metadata/42/station/example";
        for stations in [
            json!([{"Genre":[{"key":"/library/sections/1/genre/7"}],"key":key}]),
            json!({"key":"/bad","Metadata":[{"Image":{"key":"/photo/x"},"key":key}]}),
        ] {
            let item = Item {
                stations,
                ..Default::default()
            };
            assert_eq!(station_key(&item, &base).unwrap().as_deref(), Some(key));
        }
    }
}

#[cfg(kani)]
mod proofs {
    use super::*;

    /// From any loaded state, owing and paying keep `pending` at most
    /// MAX_PENDING once owed, and never panic.
    #[kani::proof]
    fn refill_pending_stays_bounded() {
        let mut refill = Refill {
            pending: kani::any(),
            instance: kani::any(),
            version: kani::any(),
        };
        refill.owe();
        assert!(refill.pending <= Refill::MAX_PENDING);
        for _ in 0..3 {
            if kani::any() {
                refill.owe();
            } else {
                refill.paid();
            }
            assert!(refill.pending <= Refill::MAX_PENDING);
        }
    }
}
