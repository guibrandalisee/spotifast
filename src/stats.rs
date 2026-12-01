//! Listening statistics, built only from plays made in this app.
//!
//! The play history keeps a few hundred plays and merges them with Spotify's
//! recently played list, which is too short and too mixed for statistics. This
//! module keeps a compact tally beside it: for each local calendar day, how
//! many plays and how many milliseconds each song and artist got, and how many
//! plays began in each hour. Days older than [`KEPT_DAYS`] are dropped.
//!
//! It is fed by [`crate::history::History::record`], so a play counts here
//! exactly when it counts in the history, and a play merged in from Spotify's
//! recently played list never does. The tally stays on this computer.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use jiff::civil::Date;
use serde::{Deserialize, Serialize};

use crate::api::models::{Album, ArtistRef, Image, Track};

/// How many calendar days of tallies are kept.
pub const KEPT_DAYS: usize = 400;

/// The newest layout of the file this build writes.
const VERSION: u32 = 1;

/// Plays and listening time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tally {
    #[serde(default)]
    pub plays: u32,
    #[serde(default)]
    pub ms: u64,
}

impl Tally {
    fn add(&mut self, other: Tally) {
        self.plays = self.plays.saturating_add(other.plays);
        self.ms = self.ms.saturating_add(other.ms);
    }
}

/// One local calendar day.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Day {
    /// By song URI.
    #[serde(default)]
    tracks: HashMap<String, Tally>,
    /// By artist key: the artist id, or the name when Spotify gave no id.
    #[serde(default)]
    artists: HashMap<String, Tally>,
    /// Plays by the local hour they began in.
    #[serde(default)]
    hours: [u32; 24],
}

/// What a row needs to show an artist.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ArtistInfo {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: String,
}

/// The tallies, by day, with the names to show them under.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Stats {
    #[serde(default)]
    version: u32,
    /// Keyed by local date, `YYYY-MM-DD`, so key order is date order.
    #[serde(default)]
    days: BTreeMap<String, Day>,
    /// The latest copy of each song that was played, by URI.
    #[serde(default)]
    tracks: HashMap<String, Track>,
    #[serde(default)]
    artists: HashMap<String, ArtistInfo>,
    #[serde(skip)]
    dirty: bool,
    #[serde(skip)]
    revision: u64,
}

/// A stretch of time to summarise.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Period {
    Week,
    Month,
    Year,
    All,
}

impl Period {
    /// How many calendar days, today included, or all of them.
    fn days(self) -> Option<i64> {
        match self {
            Period::Week => Some(7),
            Period::Month => Some(28),
            Period::Year => Some(365),
            Period::All => None,
        }
    }
}

/// A song ranked in a period.
#[derive(Clone, Debug, PartialEq)]
pub struct RankedTrack {
    pub track: Track,
    pub tally: Tally,
}

/// An artist ranked in a period.
#[derive(Clone, Debug, PartialEq)]
pub struct RankedArtist {
    pub artist: ArtistInfo,
    pub tally: Tally,
}

/// Everything the Your stats page shows for one period.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub plays: u32,
    pub minutes: u64,
    pub songs: usize,
    pub artists: usize,
    pub top_tracks: Vec<RankedTrack>,
    pub top_artists: Vec<RankedArtist>,
    /// Plays by local hour of the day, midnight first.
    pub by_hour: [u32; 24],
    /// Plays by weekday, Monday first.
    pub by_weekday: [u32; 7],
}

const TOP_TRACKS: usize = 10;
const TOP_ARTISTS: usize = 8;

fn date_key(date: Date) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
}

fn artist_key(artist: &ArtistRef) -> Option<String> {
    artist
        .id
        .clone()
        .filter(|id| !id.is_empty())
        .or_else(|| Some(artist.name.clone()).filter(|name| !name.is_empty()))
}

/// Keeps what the page shows of a song, and nothing else.
fn slim(track: &Track) -> Track {
    Track {
        id: track.id.clone(),
        name: track.name.clone(),
        uri: track.uri.clone(),
        duration_ms: track.duration_ms,
        artists: track.artists.clone(),
        album: track.album.as_ref().map(|album| Album {
            id: album.id.clone(),
            name: album.name.clone(),
            images: album
                .images
                .first()
                .map(|image| {
                    vec![Image {
                        url: image.url.clone(),
                        width: None,
                        height: None,
                    }]
                })
                .unwrap_or_default(),
            ..Album::default()
        }),
        ..Track::default()
    }
}

impl Stats {
    /// The file the tally lives in, beside the play history.
    pub fn path_beside(history_file: &Path) -> std::path::PathBuf {
        history_file.with_file_name("stats.json")
    }

    /// Reads the tally, or returns an empty one if the file is missing or
    /// unreadable. Fields a file lacks take their defaults.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<Stats>(&text).ok())
            .unwrap_or_default()
    }

    /// Writes the tally if it changed, through a temporary file and a rename
    /// so a crash never leaves half a file.
    pub fn save(&mut self, path: &Path) {
        if !self.dirty {
            return;
        }
        self.dirty = false;
        self.version = VERSION;
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let text = match serde_json::to_string(self) {
            Ok(text) => text,
            Err(error) => {
                log::warn!("could not write the listening statistics: {error}");
                return;
            }
        };
        let temporary = path.with_extension("json.tmp");
        let written = std::fs::write(&temporary, text).and_then(|()| {
            std::fs::rename(&temporary, path).inspect_err(|_| {
                let _ = std::fs::remove_file(&temporary);
            })
        });
        if let Err(error) = written {
            log::warn!("could not write the listening statistics: {error}");
        }
    }

    /// Changes whenever the tally does, so a page can cache a summary.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn is_empty(&self) -> bool {
        self.days.is_empty()
    }

    pub fn clear(&mut self) {
        if self.days.is_empty() && self.tracks.is_empty() && self.artists.is_empty() {
            return;
        }
        self.days.clear();
        self.tracks.clear();
        self.artists.clear();
        self.touch();
    }

    fn touch(&mut self) {
        self.dirty = true;
        self.revision += 1;
    }

    /// Counts a play of `track` that began at `at`, by the system's local time.
    pub fn record(&mut self, track: &Track, at: jiff::Timestamp) {
        let local = at.to_zoned(jiff::tz::TimeZone::system());
        self.record_on(track, local.date(), local.hour() as u8);
    }

    /// Counts a play on a local `date` and `hour`. Its listening time is the
    /// song's length: the play counted after half a minute, and an estimate of
    /// the whole song is closer to the truth than the half minute.
    pub fn record_on(&mut self, track: &Track, date: Date, hour: u8) {
        if track.uri.is_empty() {
            return;
        }
        let play = Tally {
            plays: 1,
            ms: u64::from(track.duration_ms),
        };
        let day = self.days.entry(date_key(date)).or_default();
        day.tracks.entry(track.uri.clone()).or_default().add(play);
        day.hours[usize::from(hour).min(23)] += 1;
        for artist in &track.artists {
            if let Some(key) = artist_key(artist) {
                day.artists.entry(key.clone()).or_default().add(play);
                self.artists.insert(
                    key,
                    ArtistInfo {
                        id: artist.id.clone().filter(|id| !id.is_empty()),
                        name: artist.name.clone(),
                    },
                );
            }
        }
        self.tracks.insert(track.uri.clone(), slim(track));
        if self.days.len() > KEPT_DAYS {
            self.prune();
        }
        self.touch();
    }

    /// Drops the oldest days past [`KEPT_DAYS`], and names nothing else uses.
    fn prune(&mut self) {
        while self.days.len() > KEPT_DAYS {
            self.days.pop_first();
        }
        self.tracks
            .retain(|uri, _| self.days.values().any(|day| day.tracks.contains_key(uri)));
        self.artists
            .retain(|key, _| self.days.values().any(|day| day.artists.contains_key(key)));
    }

    /// What `period` held, counting back from `today`.
    pub fn summary(&self, period: Period, today: Date) -> Summary {
        let cutoff = period.days().map(|days| {
            let first = today
                .checked_sub(jiff::Span::new().days(days - 1))
                .unwrap_or(Date::MIN);
            date_key(first)
        });
        let mut tracks: HashMap<&str, Tally> = HashMap::new();
        let mut artists: HashMap<&str, Tally> = HashMap::new();
        let mut summary = Summary::default();
        let mut total = Tally::default();
        for (key, day) in &self.days {
            if cutoff.as_ref().is_some_and(|cutoff| key < cutoff) {
                continue;
            }
            for (uri, tally) in &day.tracks {
                tracks.entry(uri).or_default().add(*tally);
                total.add(*tally);
            }
            for (artist, tally) in &day.artists {
                artists.entry(artist).or_default().add(*tally);
            }
            let weekday = key
                .parse::<Date>()
                .map(|date| date.weekday().to_monday_zero_offset() as usize)
                .unwrap_or(0);
            for (hour, plays) in day.hours.iter().enumerate() {
                summary.by_hour[hour] += plays;
                summary.by_weekday[weekday] += plays;
            }
        }
        summary.plays = total.plays;
        summary.minutes = total.ms / 60_000;
        summary.songs = tracks.len();
        summary.artists = artists.len();
        summary.top_tracks = ranked(tracks, TOP_TRACKS)
            .into_iter()
            .filter_map(|(uri, tally)| {
                Some(RankedTrack {
                    track: self.tracks.get(uri)?.clone(),
                    tally,
                })
            })
            .collect();
        summary.top_artists = ranked(artists, TOP_ARTISTS)
            .into_iter()
            .filter_map(|(key, tally)| {
                Some(RankedArtist {
                    artist: self.artists.get(key)?.clone(),
                    tally,
                })
            })
            .collect();
        summary
    }
}

/// The best `limit` entries: most plays, then most time, then key order, so
/// ties never reshuffle between frames.
fn ranked(tallies: HashMap<&str, Tally>, limit: usize) -> Vec<(&str, Tally)> {
    let mut all: Vec<_> = tallies.into_iter().collect();
    all.sort_by(|a, b| {
        b.1.plays
            .cmp(&a.1.plays)
            .then(b.1.ms.cmp(&a.1.ms))
            .then(a.0.cmp(b.0))
    });
    all.truncate(limit);
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(uri: &str, artist: &str, ms: u32) -> Track {
        Track {
            uri: uri.into(),
            name: uri.into(),
            duration_ms: ms,
            artists: vec![ArtistRef {
                id: Some(artist.into()),
                name: artist.to_uppercase(),
                uri: None,
            }],
            ..Track::default()
        }
    }

    fn day(text: &str) -> Date {
        text.parse().unwrap()
    }

    #[test]
    fn counts_plays_time_songs_and_artists() {
        let mut stats = Stats::default();
        let today = day("2026-10-20");
        stats.record_on(&song("a", "x", 60_000), today, 9);
        stats.record_on(&song("a", "x", 60_000), today, 21);
        stats.record_on(&song("b", "y", 120_000), today, 21);
        let summary = stats.summary(Period::All, today);
        assert_eq!(summary.plays, 3);
        assert_eq!(summary.minutes, 4);
        assert_eq!(summary.songs, 2);
        assert_eq!(summary.artists, 2);
        assert_eq!(summary.by_hour[9], 1);
        assert_eq!(summary.by_hour[21], 2);
        // 2026-10-20 is a Tuesday.
        assert_eq!(summary.by_weekday[1], 3);
        assert_eq!(summary.top_tracks[0].track.uri, "a");
        assert_eq!(summary.top_tracks[0].tally.plays, 2);
        assert_eq!(summary.top_artists[0].artist.name, "X");
    }

    #[test]
    fn periods_include_only_their_days() {
        let mut stats = Stats::default();
        let today = day("2026-10-20");
        stats.record_on(&song("today", "x", 1000), today, 8);
        stats.record_on(&song("week", "x", 1000), day("2026-10-14"), 8);
        stats.record_on(&song("before-week", "x", 1000), day("2026-10-13"), 8);
        stats.record_on(&song("month", "x", 1000), day("2026-09-23"), 8);
        stats.record_on(&song("before-month", "x", 1000), day("2026-09-22"), 8);
        stats.record_on(&song("old", "x", 1000), day("2025-10-21"), 8);
        stats.record_on(&song("too-old", "x", 1000), day("2025-10-20"), 8);
        assert_eq!(stats.summary(Period::Week, today).plays, 2);
        assert_eq!(stats.summary(Period::Month, today).plays, 4);
        assert_eq!(stats.summary(Period::Year, today).plays, 6);
        assert_eq!(stats.summary(Period::All, today).plays, 7);
    }

    #[test]
    fn ties_rank_by_time_then_by_name() {
        let mut stats = Stats::default();
        let today = day("2026-10-20");
        stats.record_on(&song("b", "x", 1000), today, 8);
        stats.record_on(&song("a", "x", 1000), today, 8);
        stats.record_on(&song("c", "x", 5000), today, 8);
        let order: Vec<_> = stats
            .summary(Period::All, today)
            .top_tracks
            .into_iter()
            .map(|ranked| ranked.track.uri)
            .collect();
        assert_eq!(order, ["c", "a", "b"]);
    }

    #[test]
    fn old_days_are_dropped_with_the_names_only_they_used() {
        let mut stats = Stats::default();
        let start = day("2024-01-01");
        stats.record_on(&song("first", "gone", 1000), start, 8);
        for offset in 1..=KEPT_DAYS as i64 {
            let date = start.checked_add(jiff::Span::new().days(offset)).unwrap();
            stats.record_on(&song("again", "kept", 1000), date, 8);
        }
        assert_eq!(stats.days.len(), KEPT_DAYS);
        assert!(!stats.tracks.contains_key("first"));
        assert!(!stats.artists.contains_key("gone"));
        assert!(stats.tracks.contains_key("again"));
    }

    #[test]
    fn a_file_missing_every_field_still_loads() {
        let old: Stats = serde_json::from_str("{}").unwrap();
        assert!(old.is_empty());
        let hours = "[0,0,0,0,0,0,0,0,0,3,0,0,0,0,0,0,0,0,0,0,0,0,0,0]";
        let text = format!(r#"{{"days":{{"2026-10-20":{{"hours":{hours}}}}},"future":1}}"#);
        let partial: Stats = serde_json::from_str(&text).unwrap();
        assert_eq!(
            partial.summary(Period::All, day("2026-10-20")).by_hour[9],
            3
        );
    }

    #[test]
    fn the_file_round_trips_and_clearing_forgets() {
        let directory =
            std::env::temp_dir().join(format!("spotifast-stats-{}", std::process::id()));
        let path = directory.join("stats.json");
        let mut stats = Stats::default();
        stats.record_on(&song("a", "x", 60_000), day("2026-10-20"), 9);
        stats.save(&path);
        let mut loaded = Stats::load(&path);
        assert_eq!(loaded.summary(Period::All, day("2026-10-20")).plays, 1);
        loaded.clear();
        loaded.save(&path);
        assert!(Stats::load(&path).is_empty());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn a_play_without_a_uri_is_ignored() {
        let mut stats = Stats::default();
        stats.record_on(&Track::default(), day("2026-10-20"), 1);
        assert!(stats.is_empty());
    }
}
