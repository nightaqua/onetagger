use anyhow::Error;
use std::path::Path;
use std::thread::Builder;
use std::num::{NonZeroU16, NonZeroU32};
use std::time::{Duration, SystemTime};
use onetagger_player::rodio::source::{Source, UniformSourceIterator};
use serde::{Serialize, Deserialize};
use serde_json::{json, Value};
use songrec::{SignatureGenerator, DecodedSignature};
use onetagger_player::AudioSources;
use uuid::Uuid;

pub struct Shazam;

/// Rotating set of Android user agents, mirrors what the Shazam app sends
static USER_AGENTS: [&str; 4] = [
    "Shazam/1140020000 CFNetwork/1240.0.4 Darwin/20.5.0",
    "Shazam/24.16.0 (Android; 13)",
    "Shazam/23.36.0 (Android; 12)",
    "Shazam/24.44.0 (Android; 14)",
];

impl Shazam {
    /// Recognize song on Shazam from path, returns Track, Duration
    pub fn recognize_from_file(path: impl AsRef<Path>) -> Result<(ShazamTrack, u128), Error> {
        // Load file
        let source = AudioSources::from_path(path)?;
        let duration = source.duration();

        // Wrap sample rate and channel conversions using modern NonZero rules
        let conv = UniformSourceIterator::new(
            source.get_source()?,
            NonZeroU16::new(1).unwrap(),
            NonZeroU32::new(16000).unwrap()
        );

        // Extract 12s segment from middle and down-scale floating samples back to standard i16 bounds
        let buffer: Vec<i16> = if duration >= 12000 {
            // ((duration / 1000) * 16KHz) / 2 (half duration) - (6 * 16KHz) seconds.
            conv.skip((duration * 8 - 96000) as usize)
                .take(16000 * 12)
                .map(|s| (s * 32767.0) as i16)
                .collect()
        } else {
            conv.map(|s| (s * 32767.0) as i16)
                .collect()
        };

        // Calculating signature requires 6MB stack, because it allocates >2MB of buffers for some reason
        let signature = Builder::new()
            .stack_size(1024 * 1024 * 6)
            .spawn(move || { SignatureGenerator::make_signature_from_buffer(&buffer) })
            .unwrap()
            .join()
            .unwrap();

        // NOTE: Not using songrec::recognize_song_from_signature here - it blindly runs
        // serde_json::from_str on the response body even on non-2xx / empty / HTML
        // responses (Shazam's endpoint has no stable error format), which surfaces as an
        // opaque "expected value at line 1 column 1" error instead of a readable one.
        let response = Self::recognize_song_from_signature(&signature, 0)?;
        let response: ShazamResponse = serde_json::from_value(response)
            .map_err(|e| anyhow!("Shazam returned an unexpected response shape (endpoint may have changed): {e}"))?;
        let track = response.track.ok_or(anyhow!("Shazam returned no matches!"))?;
        Ok((track, duration))
    }

    /// Send the signature to Shazam's undocumented endpoint, same protocol as songrec,
    /// but fails with a readable error instead of trying to parse non-JSON bodies as JSON.
    fn recognize_song_from_signature(signature: &DecodedSignature, retry: u32) -> Result<Value, Error> {
        let timestamp_ms = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH)?.as_millis();

        let post_data = json!({
            "geolocation": {
                "altitude": 300,
                "latitude": 45,
                "longitude": 2
            },
            "signature": {
                "samplems": (signature.number_samples as f32 / signature.sample_rate_hz as f32 * 1000.) as u32,
                "timestamp": timestamp_ms as u32,
                "uri": signature.encode_to_uri().map_err(|e| anyhow!("{e}"))?
            },
            "timestamp": timestamp_ms as u32,
            "timezone": "Europe/Paris"
        });

        let uuid_1 = Uuid::new_v4().hyphenated().to_string().to_uppercase();
        let uuid_2 = Uuid::new_v4().hyphenated().to_string();
        let url = format!("https://amp.shazam.com/discovery/v5/en/US/android/-/tag/{uuid_1}/{uuid_2}");

        let client = reqwest::blocking::Client::new();
        let response = client.post(&url)
            .timeout(Duration::from_secs(30))
            .query(&[
                ("sync", "true"),
                ("webv3", "true"),
                ("sampling", "true"),
                ("connected", ""),
                ("shazamapiversion", "v3"),
                ("sharehub", "true"),
                ("video", "v3")
            ])
            .header("User-Agent", USER_AGENTS[(timestamp_ms as usize) % USER_AGENTS.len()])
            .header("Content-Language", "en_US")
            .json(&post_data)
            .send()
            .map_err(|e| anyhow!("Failed to reach Shazam: {e}"))?;

        let status = response.status();

        // Rate limit - same backoff behavior as before
        if status.as_u16() == 429 {
            if retry >= 5 {
                return Err(anyhow!("Shazam rate limit reached too high delays"));
            }
            let secs = 8 + 2u64.pow(retry);
            warn!("Shazam rate limit, retrying in {secs}s...");
            if !onetagger_shared::interruptible_sleep(Duration::from_secs(secs)) {
                return Err(anyhow!("Tagging stopped by user"));
            }
            return Self::recognize_song_from_signature(signature, retry + 1);
        }

        let status_code = status.as_u16();
        let text = response.text().map_err(|e| anyhow!("Failed to read Shazam response: {e}"))?;

        // Shazam has no documented error format - a non-2xx or an unparseable body most likely
        // means a block page, empty response, or the endpoint has changed. Surface that clearly
        // instead of feeding the raw text into a JSON parser that then errors on line 1 column 1.
        serde_json::from_str(&text).map_err(|_| {
            if status.is_success() {
                anyhow!("Shazam returned an empty or non-JSON response (status {status_code}) - it may be blocking this request")
            } else {
                anyhow!("Shazam returned an error (status {status_code}) - it may be rate-limiting or blocking this request")
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShazamResponse {
    pub timestamp: u64,
    pub tagid: String,
    pub track: Option<ShazamTrack>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShazamTrack {
    pub albumadamid: Option<String>,
    pub artists: Option<Vec<ShazamSmall>>,
    pub genres: Option<ShazamGenres>,
    pub images: Option<ShazamImages>,
    pub isrc: Option<String>,
    pub key: String,
    pub sections: Vec<ShazamSection>,
    /// Song title
    pub title: String,
    /// Artist
    pub subtitle: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShazamSmall {
    pub adamid: String,
    pub id: String
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShazamGenres {
    pub primary: Option<String>
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShazamImages {
    pub background: String,
    pub coverart: String,
    pub coverarthq: String
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ShazamSection {
    MetaSection {
        metadata: Vec<ShazamMetadataSection>
    },
    ArtistSection {
        id: String,
        name: String,
        tabname: String,
        // Has to == "ARTIST"
        #[serde(rename = "type")]
        _type: String
    },
    Other {}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShazamMetadataSection {
    pub text: String,
    pub title: String
}