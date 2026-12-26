//! OPML 2.0 export and import for daemon-local playlists.
//!
//! The exporter writes one playlist outline with one child outline
//! per track. The parser rejects DTDs, entity declarations and
//! oversized documents before it builds the track list.

use std::{fmt::Write as _, io::Cursor};

use quick_xml::{
    XmlVersion,
    events::{BytesStart, Event},
    reader::Reader,
};
use thiserror::Error;

use crate::{local_playlists::LocalPlaylist, model::Track};
use common_structs::ProviderId;

/// Largest OPML document the importer accepts.
pub const MAX_OPML_BYTES: usize = 2 * 1024 * 1024;

/// One track outline from an OPML document. Missing attributes are
/// empty strings so the importer can report the exact reason.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OpmlTrack {
    pub title: String,
    pub provider: String,
    pub track_id: String,
    pub artist: String,
    pub album: String,
    pub duration: String,
    pub url: Option<String>,
    pub path: Option<String>,
}

/// The parsed contents of one OPML document.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParsedOpml {
    pub title: String,
    pub tracks: Vec<OpmlTrack>,
}

/// An OPML parse error.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum OpmlError {
    #[error("OPML document is too large")]
    TooLarge,
    #[error("OPML document contains a DTD or entity declaration")]
    DtdForbidden,
    #[error("OPML root element must be opml")]
    WrongRoot,
    #[error("OPML version must be 2.0")]
    WrongVersion,
    #[error("OPML document has no body")]
    MissingBody,
    #[error("OPML document is not valid XML: {0}")]
    InvalidXml(String),
}

/// Export one local playlist as an OPML 2.0 document.
pub fn export_opml(playlist: &LocalPlaylist) -> String {
    let mut output = String::new();
    output.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    output.push_str("<opml version=\"2.0\">\n");
    output.push_str("  <head>\n");
    output.push_str("    <title>");
    output.push_str(&escape_xml(&playlist.name));
    output.push_str("</title>\n");
    output.push_str("  </head>\n");
    output.push_str("  <body>\n");
    let _ = writeln!(
        output,
        "    <outline text=\"{}\">",
        escape_xml(&playlist.name)
    );
    for track in &playlist.tracks {
        output.push_str("      <outline type=\"track\"");
        push_attribute(&mut output, "text", &track.title);
        push_attribute(&mut output, "provider", track.provider.as_str());
        push_attribute(&mut output, "trackId", &track.track_id);
        push_attribute(&mut output, "artist", &track.author);
        push_attribute(&mut output, "album", &track.album);
        push_attribute(&mut output, "duration", &track.duration);
        if track.provider == ProviderId::Local {
            if let Some(path) = local_path(track) {
                push_attribute(&mut output, "path", path);
            }
        } else if let Some(source) = track.source.as_deref() {
            push_attribute(&mut output, "url", &redact_url(&source.url));
        }
        output.push_str("/>\n");
    }
    output.push_str("    </outline>\n");
    output.push_str("  </body>\n");
    output.push_str("</opml>\n");
    output
}

/// The path of one local track, from its source URL.
fn local_path(track: &Track) -> Option<&str> {
    let source = track.source.as_deref()?;
    Some(source.url.strip_prefix("file://").unwrap_or(&source.url))
}

/// Remove URL credentials, the query string and the fragment.
pub fn redact_url(raw: &str) -> String {
    let Ok(mut url) = url::Url::parse(raw) else {
        return raw.split(['?', '#']).next().unwrap_or(raw).to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

fn push_attribute(output: &mut String, name: &str, value: &str) {
    let _ = write!(output, " {name}=\"{}\"", escape_xml(value));
}

fn escape_xml(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            '\t' | '\n' | '\r' => output.push(character),
            character if character.is_control() => {}
            character => output.push(character),
        }
    }
    output
}

/// Parse one OPML 2.0 document. The document must have a body and one
/// playlist outline. Track outlines become [`OpmlTrack`] values.
pub fn parse_opml(opml: &str) -> Result<ParsedOpml, OpmlError> {
    if opml.len() > MAX_OPML_BYTES {
        return Err(OpmlError::TooLarge);
    }
    let lower = opml.to_ascii_lowercase();
    if lower.contains("<!doctype") || lower.contains("<!entity") {
        return Err(OpmlError::DtdForbidden);
    }

    let mut reader = Reader::from_reader(Cursor::new(opml.as_bytes()));
    let mut buffer = Vec::new();
    let mut stack = Vec::new();
    let mut root_seen = false;
    let mut body_seen = false;
    let mut in_head = false;
    let mut in_title = false;
    let mut title_text = String::new();

    let mut parsed = ParsedOpml::default();

    loop {
        match reader.read_event_into(&mut buffer) {
            Ok(Event::Start(event)) => {
                let name = local_name(&event);
                if stack.is_empty() {
                    check_root(&event, &mut root_seen)?;
                }
                if name == "head" {
                    in_head = true;
                }
                if name == "title" && in_head {
                    in_title = true;
                }
                if name == "body" {
                    body_seen = true;
                }
                if name == "outline" {
                    read_outline(&event, &mut parsed);
                }
                stack.push(name);
            }
            Ok(Event::Empty(event)) => {
                let name = local_name(&event);
                if stack.is_empty() {
                    check_root(&event, &mut root_seen)?;
                }
                if name == "outline" {
                    read_outline(&event, &mut parsed);
                }
            }
            Ok(Event::End(event)) => {
                let name = event.local_name().into_inner().to_string();
                if name == "title" {
                    in_title = false;
                }
                if name == "head" {
                    in_head = false;
                }
                stack.pop();
            }
            Ok(Event::Text(event)) if in_title => {
                title_text.push_str(&event.xml10_content());
            }
            Ok(Event::CData(event)) if in_title => {
                title_text.push_str(&event.into_inner());
            }
            Ok(Event::GeneralRef(reference)) if in_title => {
                let raw = format!("&{};", reference.into_inner());
                match quick_xml::escape::unescape(&raw) {
                    Ok(text) => title_text.push_str(&text),
                    Err(error) => return Err(OpmlError::InvalidXml(error.to_string())),
                }
            }
            Ok(Event::DocType(_)) => return Err(OpmlError::DtdForbidden),
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => return Err(OpmlError::InvalidXml(error.to_string())),
        }
        buffer.clear();
    }

    if !root_seen {
        return Err(OpmlError::WrongRoot);
    }
    if !body_seen {
        return Err(OpmlError::MissingBody);
    }
    let head_title = title_text.trim();
    if !head_title.is_empty() {
        parsed.title = head_title.to_string();
    }
    Ok(parsed)
}

fn check_root(event: &BytesStart<'_>, root_seen: &mut bool) -> Result<(), OpmlError> {
    if *root_seen {
        return Err(OpmlError::WrongRoot);
    }
    if local_name(event) != "opml" {
        return Err(OpmlError::WrongRoot);
    }
    let version = attribute(event, "version").unwrap_or_default();
    if version != "2.0" {
        return Err(OpmlError::WrongVersion);
    }
    *root_seen = true;
    Ok(())
}

fn local_name(event: &BytesStart<'_>) -> String {
    event.local_name().into_inner().to_string()
}

fn attribute(event: &BytesStart<'_>, key: &str) -> Option<String> {
    event
        .attributes()
        .filter_map(Result::ok)
        .find(|attribute| attribute.key.as_ref() == key)
        .and_then(|attribute| attribute.normalized_value(XmlVersion::Implicit1_0).ok())
        .map(|value| value.into_owned())
}

fn attribute_any(event: &BytesStart<'_>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| attribute(event, key))
}

fn read_outline(event: &BytesStart<'_>, parsed: &mut ParsedOpml) {
    if attribute(event, "type").as_deref() == Some("track") {
        parsed.tracks.push(OpmlTrack {
            title: attribute_any(event, &["text", "title"]).unwrap_or_default(),
            provider: attribute(event, "provider")
                .map(|value| value.trim().to_string())
                .unwrap_or_default(),
            track_id: attribute_any(event, &["trackId", "trackid"])
                .map(|value| value.trim().to_string())
                .unwrap_or_default(),
            artist: attribute(event, "artist").unwrap_or_default(),
            album: attribute(event, "album").unwrap_or_default(),
            duration: attribute(event, "duration").unwrap_or_default(),
            url: attribute(event, "url").filter(|value| !value.trim().is_empty()),
            path: attribute(event, "path").filter(|value| !value.trim().is_empty()),
        });
    } else if parsed.title.is_empty() {
        parsed.title = attribute_any(event, &["text", "title"])
            .unwrap_or_default()
            .trim()
            .to_string();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common_structs::{MediaKind, TrackSource};

    fn track(provider: ProviderId, id: &str) -> Track {
        Track {
            provider,
            track_id: id.to_string(),
            title: "Song & More".to_string(),
            author: "Artist".to_string(),
            album: "Album".to_string(),
            duration: "3:24".to_string(),
            source: Some(Box::new(TrackSource {
                url: "https://user:secret@example.com/song.mp3?token=hidden#part".to_string(),
                mime: Some("audio/mpeg".to_string()),
                length: None,
                seekable: true,
                kind: MediaKind::Audio,
            })),
            formats: Vec::new(),
            metadata: None,
            liked: None,
        }
    }

    #[test]
    fn export_redacts_urls_and_escapes_values() {
        let playlist = LocalPlaylist {
            id: "a".repeat(32),
            name: "Road <trip> & more".to_string(),
            tracks: vec![track(ProviderId::Youtube, "abcdefghijk")],
        };

        let xml = export_opml(&playlist);

        assert!(xml.contains("<title>Road &lt;trip&gt; &amp; more</title>"));
        assert!(xml.contains("text=\"Song &amp; More\""));
        assert!(xml.contains("url=\"https://example.com/song.mp3\""));
        assert!(!xml.contains("secret"));
        assert!(!xml.contains("token=hidden"));
    }

    #[test]
    fn export_and_import_round_trip() {
        let playlist = LocalPlaylist {
            id: "a".repeat(32),
            name: "Mix".to_string(),
            tracks: vec![
                track(ProviderId::Youtube, "abcdefghijk"),
                Track {
                    provider: ProviderId::Local,
                    track_id: "b".repeat(32),
                    title: "Local Song".to_string(),
                    author: String::new(),
                    album: "Local files".to_string(),
                    duration: "1:00".to_string(),
                    source: Some(Box::new(TrackSource {
                        url: "file:///music/Song.mp3".to_string(),
                        mime: None,
                        length: None,
                        seekable: true,
                        kind: MediaKind::Audio,
                    })),
                    formats: Vec::new(),
                    metadata: None,
                    liked: None,
                },
            ],
        };

        let parsed = parse_opml(&export_opml(&playlist)).unwrap();

        assert_eq!(parsed.title, "Mix");
        assert_eq!(parsed.tracks.len(), 2);
        assert_eq!(parsed.tracks[0].provider, "youtube");
        assert_eq!(parsed.tracks[0].track_id, "abcdefghijk");
        assert_eq!(parsed.tracks[0].title, "Song & More");
        assert_eq!(
            parsed.tracks[0].url.as_deref(),
            Some("https://example.com/song.mp3")
        );
        assert_eq!(parsed.tracks[1].provider, "local");
        assert_eq!(parsed.tracks[1].path.as_deref(), Some("/music/Song.mp3"));
        assert!(parsed.tracks[1].url.is_none());
    }

    #[test]
    fn import_rejects_dtds_entities_and_bad_root() {
        let dtd = r#"<!DOCTYPE opml [<!ENTITY xxe SYSTEM "file:///etc/passwd">]>
            <opml version="2.0"><head><title>&xxe;</title></head><body/></opml>"#;
        assert_eq!(parse_opml(dtd), Err(OpmlError::DtdForbidden));
        assert_eq!(
            parse_opml(r#"<rss version="2.0"><body/></rss>"#),
            Err(OpmlError::WrongRoot)
        );
        assert_eq!(
            parse_opml(r#"<opml version="1.0"><body/></opml>"#),
            Err(OpmlError::WrongVersion)
        );
        assert_eq!(
            parse_opml(r#"<opml version="2.0"><head/></opml>"#),
            Err(OpmlError::MissingBody)
        );
    }

    #[test]
    fn import_limit_rejects_oversized_documents() {
        let large = format!(
            "<opml version=\"2.0\"><body>{}</body></opml>",
            " ".repeat(MAX_OPML_BYTES)
        );
        assert_eq!(parse_opml(&large), Err(OpmlError::TooLarge));
    }

    #[test]
    fn import_keeps_unknown_tracks_for_the_caller_to_report() {
        let xml = r#"<opml version="2.0"><head><title>   </title></head><body>
            <outline text="Imported">
                <outline type="track" text="Unknown" provider="spotify" trackId="abc"/>
            </outline>
        </body></opml>"#;
        let parsed = parse_opml(xml).unwrap();
        assert_eq!(parsed.title, "Imported");
        assert_eq!(parsed.tracks.len(), 1);
        assert_eq!(parsed.tracks[0].provider, "spotify");
    }
}
