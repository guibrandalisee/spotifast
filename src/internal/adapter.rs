//! Converts native catalogue responses to the application's established models.
use super::{Client, protocol_error};
use crate::api::client::Result;
use reqwest::Method;
use serde_json::{Value, json};

const QUEUE_METADATA_BATCH_SIZE: usize = 100;

/// Keep the resolver's order, with a song seed first and no duplicates.
fn radio_uris(context: &Value, seed: &str) -> Result<Vec<String>> {
    use base64::Engine as _;
    use librespot_core::{SpotifyUri, spotify_id::SpotifyId};

    let pages = context["pages"].as_array().ok_or_else(protocol_error)?;
    let mut seen = std::collections::HashSet::new();
    let seed = SpotifyUri::from_uri(seed)
        .ok()
        .filter(|uri| matches!(uri, SpotifyUri::Track { .. }));
    let songs = pages
        .iter()
        .flat_map(|page| items(&page["tracks"]))
        .filter_map(|track| {
            let uri = text(&track["uri"]);
            if !uri.is_empty() {
                SpotifyUri::from_uri(uri).ok()
            } else {
                let gid = base64::engine::general_purpose::STANDARD
                    .decode(text(&track["gid"]))
                    .ok()?;
                SpotifyId::from_raw(&gid)
                    .ok()
                    .map(|id| SpotifyUri::Track { id })
            }
        })
        .filter(|uri| matches!(uri, SpotifyUri::Track { .. }));
    let uris: Vec<_> = seed
        .into_iter()
        .chain(songs)
        .filter_map(|uri| uri.to_uri().ok())
        .filter(|uri| seen.insert(uri.clone()))
        .collect();
    if uris.is_empty() {
        return Err(protocol_error());
    }
    Ok(uris)
}

/// Responses can arrive in a different order and can omit unavailable songs.
/// Keep the resolver's requested URI as the key, including for relinked tracks.
fn radio_tracks(
    uris: &[String],
    mut metadata: std::collections::HashMap<String, crate::api::models::Track>,
) -> Vec<crate::api::models::Track> {
    uris.iter().filter_map(|uri| metadata.remove(uri)).collect()
}

fn queue_metadata_uris(state: &Value) -> Vec<&str> {
    let mut seen = std::collections::HashSet::new();
    std::iter::once(text(at(state, "/track/uri")))
        .filter(|uri| !uri.is_empty())
        .chain(
            items(&state["next_tracks"])
                .iter()
                .map(|track| text(&track["uri"]))
                .filter(|uri| {
                    uri.starts_with("spotify:track:") || uri.starts_with("spotify:episode:")
                }),
        )
        .filter(|uri| seen.insert(*uri))
        .collect()
}

fn queue_from_metadata(
    state: &Value,
    metadata: &std::collections::HashMap<String, Value>,
) -> Value {
    let current = metadata
        .get(text(at(state, "/track/uri")))
        .unwrap_or(&Value::Null);
    // Use requested URIs as keys even when Spotify substitutes a release.
    // Repeated positions stay repeated, independently of response order.
    let queue: Vec<_> = items(&state["next_tracks"])
        .iter()
        .filter_map(|track| metadata.get(text(&track["uri"])))
        .collect();
    json!({"currently_playing":current,"queue":queue})
}

fn at<'a>(value: &'a Value, path: &str) -> &'a Value {
    value.pointer(path).unwrap_or(&Value::Null)
}
fn number(value: &Value) -> u64 {
    value
        .as_u64()
        .or_else(|| value.as_str().and_then(|v| v.parse().ok()))
        .unwrap_or_default()
}
fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn cluster_devices(cluster: &Value) -> Result<Option<&serde_json::Map<String, Value>>> {
    let cluster = cluster.as_object().ok_or_else(protocol_error)?;
    cluster
        .get("devices")
        .map(|devices| devices.as_object().ok_or_else(protocol_error))
        .transpose()
}

fn active_cluster_device(cluster: &Value) -> Option<(&str, &Value)> {
    let id = cluster["active_device_id"]
        .as_str()
        .filter(|id| !id.is_empty())?;
    let device = cluster["devices"]
        .as_object()?
        .get(id)
        .filter(|device| device.is_object())?;
    Some((id, device))
}

/// Both timestamps belong to Spotify's clock. Never compare them with the
/// computer's wall clock, which may be wrong or change during playback.
fn connect_position(cluster: &Value, elapsed: std::time::Duration) -> Result<(u64, u64, bool)> {
    let state = &cluster["player_state"];
    let playing = state["is_playing"].as_bool().unwrap_or(false)
        && !state["is_paused"].as_bool().unwrap_or(false);
    let server_time = number(&cluster["server_timestamp_ms"]);
    let position_time = number(&state["timestamp"]);
    // A paused position needs no extrapolation. For a playing device, missing
    // timestamps must not silently bring the unsynchronised wall clock back.
    if playing && (server_time == 0 || position_time == 0) {
        return Err(protocol_error());
    }
    let elapsed_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let now = server_time.saturating_add(elapsed_ms);
    let position = number(&state["position_as_of_timestamp"])
        .saturating_add(if playing {
            now.saturating_sub(position_time)
        } else {
            0
        })
        .min(number(&state["duration"]));
    Ok((position, now, playing))
}

fn items(value: &Value) -> &[Value] {
    value.as_array().map(Vec::as_slice).unwrap_or_default()
}
fn entity(value: &Value) -> Value {
    let wrapper = if value.get("item").is_some() {
        &value["item"]
    } else if value.get("itemV2").is_some() {
        &value["itemV2"]
    } else if value.get("track").is_some() {
        &value["track"]
    } else if value.get("entity").is_some() {
        &value["entity"]
    } else {
        value
    };
    let mut data = wrapper.get("data").unwrap_or(wrapper).clone();
    if data["uri"].is_null() && data.is_object() {
        data["uri"] = wrapper["_uri"].clone();
    }
    data
}
fn identity(value: &Value) -> Value {
    let uri = text(&value["uri"]);
    json!({"uri":uri,"id":uri.rsplit(':').next().unwrap_or_default(),"name":value["name"]})
}
fn artists(value: &Value) -> Vec<Value> {
    items(at(value, "/artists/items"))
        .iter()
        .chain(items(at(value, "/firstArtist/items")))
        .chain(items(at(value, "/otherArtists/items")))
        .map(|artist| artist_shape(&entity(artist)))
        .collect()
}
fn artist_shape(value: &Value) -> Value {
    let mut result = identity(value);
    result["name"] = at(value, "/profile/name").clone();
    result["images"] = at(value, "/visuals/avatarImage/sources").clone();
    result["followers"] =
        json!({"total":at(value,"/stats/followers").as_u64().unwrap_or_default()});
    result
}
/// The artist page's own view of `queryArtistOverview`: the plain artist
/// shape plus everything the page shows beyond it. Every part is optional, so
/// a response that lacks one still yields the rest.
fn artist_overview_shape(a: &Value) -> Value {
    let mut result = artist_shape(a);
    if let Some(listeners) = at(a, "/stats/monthlyListeners").as_u64() {
        result["monthly_listeners"] = json!(listeners);
    }
    if let Some(rank) = at(a, "/stats/worldRank").as_u64().filter(|rank| *rank > 0) {
        result["world_rank"] = json!(rank);
    }
    let biography = plain_text(text(at(a, "/profile/biography/text")));
    if !biography.is_empty() {
        result["biography"] = json!(biography);
    }
    let header = at(a, "/visuals/headerImage/sources");
    result["header_images"] = if header.is_array() {
        header.clone()
    } else {
        json!([])
    };
    result["genres"] = json!(
        items(at(a, "/profile/genres/items"))
            .iter()
            .chain(items(at(a, "/genres/items")))
            .filter_map(|genre| genre["name"].as_str().or_else(|| genre.as_str()))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    );
    if let Some(pick) = artist_pick(at(a, "/profile/pinnedItem")) {
        result["pick"] = pick;
    }
    result["appears_on"] = json!(
        items(at(a, "/relatedContent/appearsOn/items"))
            .iter()
            .filter_map(|v| items(at(v, "/releases/items")).first())
            .map(album_shape)
            .collect::<Vec<_>>()
    );
    for (field, path) in [
        ("discovered_on", "/relatedContent/discoveredOnV2/items"),
        ("featuring", "/relatedContent/featuringV2/items"),
    ] {
        result[field] = json!(
            items(at(a, path))
                .iter()
                .map(|v| convert(v, "playlist"))
                .filter(|v| text(&v["uri"]).starts_with("spotify:playlist:"))
                .collect::<Vec<_>>()
        );
    }
    result["concerts"] = json!(
        items(at(a, "/goods/events/concerts/items"))
            .iter()
            .map(|c| {
                let city = c
                    .pointer("/venue/location/name")
                    .or_else(|| c.pointer("/venue/city"))
                    .or_else(|| c.get("city"));
                let date = c
                    .pointer("/date/isoString")
                    .or_else(|| c.get("date"))
                    .filter(|date| date.is_string());
                json!({
                    "uri": c["uri"],
                    "title": c["title"],
                    "date": date,
                    "venue": at(c, "/venue/name"),
                    "city": city,
                })
            })
            .collect::<Vec<_>>()
    );
    result
}

fn artist_pick(pinned: &Value) -> Option<Value> {
    if !pinned.is_object() {
        return None;
    }
    let item = ["/itemV2", "/item"]
        .iter()
        .map(|path| at(pinned, path))
        .find(|item| item.is_object())
        .map(entity)?;
    let uri = text(&item["uri"]);
    if uri.is_empty() {
        return None;
    }
    let images = [
        at(&item, "/coverArt/sources"),
        at(&item, "/albumOfTrack/coverArt/sources"),
        at(&item, "/images/items/0/sources"),
        at(&item, "/avatarImage/sources"),
        at(pinned, "/backgroundImage/sources"),
    ]
    .into_iter()
    .find(|sources| sources.as_array().is_some_and(|s| !s.is_empty()))
    .cloned()
    .unwrap_or_else(|| json!([]));
    let kind = match text(&pinned["type"]) {
        "" => text(&item["__typename"]),
        kind => kind,
    };
    let mut label = kind.to_ascii_lowercase();
    if let Some(first) = label.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    let comment = pinned["comment"]
        .as_str()
        .map(plain_text)
        .filter(|comment| !comment.is_empty());
    Some(json!({
        "uri": uri,
        "title": item["name"],
        "subtitle": label,
        "comment": comment,
        "images": images,
    }))
}

/// Spotify's biography is HTML with links in it. The page shows plain text.
fn plain_text(html: &str) -> String {
    let mut stripped = String::with_capacity(html.len());
    let mut in_tag = false;
    for c in html.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => stripped.push(c),
            _ => {}
        }
    }
    let mut decoded = String::with_capacity(stripped.len());
    let mut rest = stripped.as_str();
    while let Some(start) = rest.find('&') {
        decoded.push_str(&rest[..start]);
        rest = &rest[start..];
        let entity = rest.find(';').filter(|end| *end <= 10).and_then(|end| {
            let c = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                "nbsp" => ' ',
                name => {
                    let number = name.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((c, end))
        });
        match entity {
            Some((c, end)) => {
                decoded.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                decoded.push('&');
                rest = &rest[1..];
            }
        }
    }
    decoded.push_str(rest);
    decoded.trim().to_string()
}

fn album_shape(value: &Value) -> Value {
    let mut result = identity(value);
    result["images"] = at(value, "/coverArt/sources").clone();
    result["artists"] = json!(artists(value));
    result["album_type"] = json!(text(&value["type"]).to_ascii_lowercase());
    result["release_date"] = value
        .pointer("/date/isoString")
        .cloned()
        .or_else(|| {
            value
                .pointer("/date/year")
                .map(|year| json!(year.to_string()))
        })
        .unwrap_or(Value::Null);
    result["total_tracks"] = album_track_list(value)["totalCount"].clone();
    result["label"] = value["label"].clone();
    result
}
/// An album's track list. Spotify's `getAlbum` now answers with `tracksV2`
/// (rows wrapped as `{"track": ...}`); older answers and nested album
/// shapes still use `tracks`.
fn album_track_list(album: &Value) -> &Value {
    match album.get("tracksV2") {
        Some(list) if !list.is_null() => list,
        _ => &album["tracks"],
    }
}
/// Other releases by the album's artist, as the native `getAlbum` response
/// nests them under `moreAlbumsByArtist`. Missing or reshaped data yields an
/// empty list, never an error: the shelf is an extra.
fn more_by_artist(album: &Value) -> Vec<Value> {
    const LIMIT: usize = 10;
    let current = text(&album["uri"]);
    let mut seen = std::collections::HashSet::new();
    let mut result = Vec::new();
    for group in items(at(album, "/moreAlbumsByArtist/items")) {
        let discography = at(group, "/discography");
        for path in ["/popularReleasesAlbums/items", "/albums/items"] {
            for row in items(at(discography, path)) {
                let shaped = convert(row, "album");
                let uri = text(&shaped["uri"]).to_string();
                if uri.is_empty() || uri == current || !seen.insert(uri) {
                    continue;
                }
                result.push(shaped);
                if result.len() == LIMIT {
                    return result;
                }
            }
        }
    }
    result
}
fn track_shape(value: &Value) -> Value {
    if value.is_null() || text(&value["__typename"]) == "NotFound" {
        return json!({"is_playable":false});
    }
    let mut result = identity(value);
    result["type"] = json!("track");
    result["duration_ms"] = json!(
        value
            .pointer("/duration/totalMilliseconds")
            .or_else(|| value.pointer("/trackDuration/totalMilliseconds"))
            .and_then(Value::as_u64)
            .unwrap_or_default()
    );
    result["explicit"] = json!(text(at(value, "/contentRating/label")) == "EXPLICIT");
    result["artists"] = json!(artists(value));
    result["track_number"] = value["trackNumber"].clone();
    result["disc_number"] = value["discNumber"].clone();
    result["play_count"] = json!(value["playcount"].as_u64().or_else(|| {
        value["playcount"]
            .as_str()
            .and_then(|count| count.parse::<u64>().ok())
    }));
    result["is_playable"] = at(value, "/playability/playable").clone();
    if value["albumOfTrack"].is_object() {
        result["album"] = album_shape(&value["albumOfTrack"]);
    }
    result
}
fn show_shape(value: &Value) -> Value {
    let mut result = identity(value);
    result["type"] = json!("show");
    result["images"] = at(value, "/coverArt/sources").clone();
    result["publisher"] = at(value, "/publisher/name").clone();
    result["description"] = value["description"].clone();
    result["html_description"] = value["htmlDescription"].clone();
    result["total_episodes"] = at(value, "/episodesV2/totalCount").clone();
    result
}
fn episode_shape(value: &Value) -> Value {
    let mut result = show_shape(value);
    result["type"] = json!("episode");
    result["duration_ms"] = json!(
        value
            .pointer("/duration/totalMilliseconds")
            .or_else(|| value.pointer("/trackDuration/totalMilliseconds"))
            .and_then(Value::as_u64)
            .unwrap_or_default()
    );
    result["release_date"] = at(value, "/releaseDate/isoString").clone();
    result["explicit"] = json!(text(at(value, "/contentRating/label")) == "EXPLICIT");
    result["is_playable"] = at(value, "/playability/playable").clone();
    result["show"] = show_shape(at(value, "/podcastV2/data"));
    result["resume_point"] = json!({"resume_position_ms":at(value,"/playedState/playPositionMilliseconds").as_u64().unwrap_or_default(),"fully_played":text(at(value,"/playedState/state"))=="FULLY_PLAYED"});
    result
}
fn playlist_shape(value: &Value) -> Value {
    let mut result = identity(value);
    result["description"] = value["description"].clone();
    result["images"] = items(at(value, "/images/items"))
        .first()
        .map(|v| v["sources"].clone())
        .unwrap_or_else(|| json!([]));
    let owner = at(value, "/ownerV2/data");
    result["owner"] = json!({"id":owner["username"],"display_name":owner.get("name").unwrap_or(&owner["displayName"]),"uri":owner["uri"]});
    result["public"] = value["isPublic"].clone();
    result["collaborative"] = json!(value["isCollaborative"].as_bool().unwrap_or_default());
    result["snapshot_id"] = value["revisionId"].clone();
    result["tracks"] =
        json!({"total":at(value,"/content/totalCount").as_u64().unwrap_or_default()});
    result
}
fn convert(value: &Value, kind: &str) -> Value {
    let data = entity(value);
    match kind {
        "track" => track_shape(&data),
        "album" => album_shape(&data),
        "artist" => artist_shape(&data),
        "show" => show_shape(&data),
        "episode" => episode_shape(&data),
        "playlist" => playlist_shape(&data),
        _ => Value::Null,
    }
}
fn page(collection: &Value, kind: &str, offset: u32, limit: u32) -> Value {
    let rows: Vec<_> = items(&collection["items"])
        .iter()
        .map(|v| convert(v, kind))
        .collect();
    page_rows(
        rows,
        collection["totalCount"].as_u64().unwrap_or_default(),
        offset,
        limit,
    )
}
fn page_rows(rows: Vec<Value>, total: u64, offset: u32, limit: u32) -> Value {
    json!({"items":rows,"total":total,"offset":offset,"limit":limit,"next":if u64::from(offset)+u64::from(limit)<total {Some((offset+limit).to_string())}else{None}})
}

impl Client {
    async fn queue_metadata(
        &self,
        uris: &[&str],
    ) -> Result<std::collections::HashMap<String, Value>> {
        let mut metadata = std::collections::HashMap::new();
        // Share the existing native transport, request limit and bounded cache.
        // Fetch many entities in each request instead of one getTrack per song.
        for chunk in uris.chunks(QUEUE_METADATA_BATCH_SIZE) {
            let parsed: Vec<_> = chunk
                .iter()
                .map(|uri| librespot_core::SpotifyUri::from_uri(uri).map_err(|_| protocol_error()))
                .collect::<Result<_>>()?;
            let (request, asked) = crate::session_reads::batch(parsed.iter());
            if asked.is_empty() {
                continue;
            }
            // The set is sorted, so changing order can reuse the same details.
            // Only metadata is cached, never the live queue or its order.
            let key = format!("queueMetadata:{}", json!(asked));
            let value = self
                .shared_reads
                .read(&self.cache, key, || {
                    Box::pin(async {
                        let response = self.extended_metadata(request).await?;
                        let metadata = crate::session_reads::answers(&asked, response)
                            .map_err(|_| protocol_error())?;
                        serde_json::to_value(metadata).map_err(|_| protocol_error())
                    })
                })
                .await?;
            let batch: std::collections::HashMap<String, Value> =
                serde_json::from_value(value).map_err(|_| protocol_error())?;
            metadata.extend(batch);
        }
        Ok(metadata)
    }

    /// Resolve a radio through the account transport, independently of the
    /// audio engine, which can be stopped while downloaded music plays.
    pub async fn radio(&self, seed: &str) -> Result<Vec<crate::api::models::Track>> {
        let started = std::time::Instant::now();
        let station = crate::util::station_uri(seed).ok_or_else(protocol_error)?;
        let context = self
            .json(Method::GET, &format!("/context-resolve/v1/{station}"), None)
            .await?;
        let resolved = started.elapsed();
        let uris = radio_uris(&context, seed)?;
        let parsed: Vec<_> = uris
            .iter()
            .map(|uri| librespot_core::SpotifyUri::from_uri(uri).map_err(|_| protocol_error()))
            .collect::<Result<_>>()?;
        let (request, asked) = crate::session_reads::batch(parsed.iter());
        let key = format!("radioMetadata:{}", json!(asked));
        let value = self
            .shared_reads
            .read(&self.cache, key, || {
                Box::pin(async {
                    let response = self.extended_metadata(request).await?;
                    let metadata = crate::session_reads::answers(&asked, response)
                        .map_err(|_| protocol_error())?;
                    let tracks: std::collections::HashMap<_, _> = metadata
                        .into_iter()
                        .filter_map(|(uri, item)| match item {
                            crate::api::models::PlayableItem::Track(track) => Some((uri, track)),
                            _ => None,
                        })
                        .collect();
                    serde_json::to_value(tracks).map_err(|_| protocol_error())
                })
            })
            .await?;
        let tracks = radio_tracks(
            &uris,
            serde_json::from_value(value).map_err(|_| protocol_error())?,
        );
        log::info!(
            "radio loaded: tracks={} resolve_ms={} metadata_ms={} total_ms={}",
            tracks.len(),
            resolved.as_millis(),
            started.elapsed().saturating_sub(resolved).as_millis(),
            started.elapsed().as_millis()
        );
        Ok(tracks)
    }

    pub async fn api_shape(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        jpeg: Option<&str>,
    ) -> Result<String> {
        let value = self.api_value(method, path, query, body, jpeg).await?;
        if value.is_null() {
            Ok(String::new())
        } else {
            serde_json::to_string(&value).map_err(|_| protocol_error())
        }
    }
    async fn api_value(
        &self,
        method: Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
        jpeg: Option<&str>,
    ) -> Result<Value> {
        let q = |name: &str| {
            query
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.as_str())
                .unwrap_or_default()
        };
        let offset = q("offset").parse::<u32>().unwrap_or_default();
        let limit = q("limit").parse::<u32>().unwrap_or(50).clamp(1, 500);
        let parts: Vec<_> = path.trim_matches('/').split('/').collect();
        if path.starts_with("/me/player") && !path.ends_with("/recently-played") {
            return self.connect(&method, path, query, body).await;
        }
        if let ["playlists", id, "images"] = parts.as_slice() {
            self.upload_cover(id, jpeg.ok_or_else(protocol_error)?)
                .await?;
            return Ok(Value::Null);
        }
        if method != Method::GET {
            return self.mutate(&method, path, q("uris"), body).await;
        }
        match parts.as_slice() {
            ["me"] => {
                let profile = self.operation("profileAttributes", json!({})).await?;
                let account = self.operation("accountAttributes", json!({})).await?;
                let p = at(&profile, "/me/profile");
                let a = at(&account, "/me/account");
                Ok(
                    json!({"id":p["username"],"display_name":p["name"],"uri":p["uri"],"images":at(p,"/avatar/sources"),"product":a["product"].as_str().map(str::to_ascii_lowercase),"country":a["country"]}),
                )
            }
            ["tracks", id] => {
                let v = self
                    .operation("getTrack", json!({"uri":format!("spotify:track:{id}")}))
                    .await?;
                Ok(track_shape(&v["trackUnion"]))
            }
            ["episodes", id] => {
                let v = self
                    .operation(
                        "getEpisodeOrChapter",
                        json!({"uri":format!("spotify:episode:{id}")}),
                    )
                    .await?;
                Ok(episode_shape(&v["episodeUnionV2"]))
            }
            ["albums", id] | ["albums", id, "tracks"] => {
                let v=self.operation("getAlbum",json!({"uri":format!("spotify:album:{id}"),"locale":"","offset":offset,"limit":limit})).await?;
                let a = &v["albumUnion"];
                let tracks = album_track_list(a);
                if parts.len() == 3 {
                    Ok(page(tracks, "track", offset, limit))
                } else {
                    let mut result = album_shape(a);
                    result["tracks"] = page(tracks, "track", offset, limit);
                    let more = more_by_artist(a);
                    if !more.is_empty() {
                        result["more_by_artist"] = json!(more);
                    }
                    Ok(result)
                }
            }
            ["shows", id] => {
                let v = self
                    .operation(
                        "queryShowMetadataV2",
                        json!({"uri":format!("spotify:show:{id}")}),
                    )
                    .await?;
                Ok(show_shape(&v["podcastUnionV2"]))
            }
            ["shows", id, "episodes"] => {
                let v=self.operation("queryPodcastEpisodes",json!({"uri":format!("spotify:show:{id}"),"offset":offset,"limit":limit,"includeEpisodeContentRatingsV2":false})).await?;
                Ok(page(
                    &v["podcastUnionV2"]["episodesV2"],
                    "episode",
                    offset,
                    limit,
                ))
            }
            ["artists", id]
            | ["artists", id, "top-tracks"]
            | ["artists", id, "related-artists"] => {
                let v=self.operation("queryArtistOverview",json!({"uri":format!("spotify:artist:{id}"),"locale":"","preReleaseV2":false})).await?;
                let a = &v["artistUnion"];
                match parts.get(2).copied() {
                    Some("top-tracks") => Ok(
                        json!({"tracks":items(at(a,"/discography/topTracks/items")).iter().map(|v|convert(v,"track")).collect::<Vec<_>>()}),
                    ),
                    Some("related-artists") => Ok(
                        json!({"artists":items(at(a,"/relatedContent/relatedArtists/items")).iter().map(|v|convert(v,"artist")).collect::<Vec<_>>()}),
                    ),
                    _ => Ok(artist_overview_shape(a)),
                }
            }
            ["artists", id, "albums"] => {
                let groups = q("include_groups");
                let (op, field) = match groups {
                    "album" => ("queryArtistDiscographyAlbums", "albums"),
                    "single" => ("queryArtistDiscographySingles", "singles"),
                    _ => ("queryArtistDiscographyAll", "all"),
                };
                let v = self
                    .operation(
                        op,
                        json!({"uri":format!("spotify:artist:{id}"),"offset":offset,"limit":limit}),
                    )
                    .await?;
                let c = &v["artistUnion"]["discography"][field];
                let rows = items(&c["items"])
                    .iter()
                    .filter_map(|v| items(at(v, "/releases/items")).first())
                    .map(album_shape)
                    .collect();
                Ok(page_rows(
                    rows,
                    c["totalCount"].as_u64().unwrap_or_default(),
                    offset,
                    limit,
                ))
            }
            ["playlists", id] | ["playlists", id, "items"] => {
                let v=self.operation("fetchPlaylist",json!({"uri":format!("spotify:playlist:{id}"),"offset":offset,"limit":if parts.len()==2{1}else{limit},"enableWatchFeedEntrypoint":false,"includeEpisodeContentRatingsV2":false})).await?;
                let p = &v["playlistV2"];
                if text(&p["__typename"]) != "Playlist" {
                    return Err(protocol_error());
                }
                if parts.len() == 2 {
                    let mut playlist = playlist_shape(p);
                    self.enrich_playlist(&mut playlist).await?;
                    Ok(playlist)
                } else {
                    let rows=items(at(p,"/content/items")).iter().map(|v|{let e=entity(v);let kind=if text(&e["__typename"])=="Episode"{"episode"}else{"track"};json!({"track":convert(v,kind),"added_at":at(v,"/addedAt/isoString"),"is_local":false})}).collect();
                    Ok(page_rows(
                        rows,
                        at(p, "/content/totalCount").as_u64().unwrap_or_default(),
                        offset,
                        limit,
                    ))
                }
            }
            ["me", "player", "recently-played"] => {
                let username = self.username().await?;
                let v=self.json(Method::GET,&format!("/recently-played/v3/user/{}/recently-played?format=json&offset=0&limit={limit}&filter=default,collection-new-episodes",urlencoding::encode(&username)),None).await?;
                let before = q("before").parse::<u64>().ok();
                let after = q("after").parse::<u64>().ok();
                let mut rows = Vec::new();
                for context in items(&v["playContexts"]) {
                    let timestamp = number(&context["lastPlayedTime"]);
                    if before.is_some_and(|before| timestamp >= before)
                        || after.is_some_and(|after| timestamp <= after)
                    {
                        continue;
                    }
                    let uri = text(&context["lastPlayedTrackUri"]);
                    if uri.starts_with("spotify:track:") {
                        let track = self.playable(uri).await?;
                        rows.push(json!({"track":track,"played_at":jiff::Timestamp::from_millisecond(i64::try_from(timestamp).map_err(|_|protocol_error())?).map_err(|_|protocol_error())?.to_string(),"context":{"uri":context["uri"],"type":text(&context["uri"]).split(':').nth(1).unwrap_or_default()}}));
                    }
                }
                Ok(json!({"items":rows,"next":null,"cursors":null}))
            }
            ["me", "episodes"] => {
                let all = self.collection_items().await?;
                let episodes: Vec<_> = all
                    .iter()
                    .filter(|item| text(&item["uri"]).starts_with("spotify:episode:"))
                    .collect();
                let total = episodes.len() as u64;
                let mut rows = Vec::new();
                for item in episodes
                    .into_iter()
                    .skip(offset as usize)
                    .take(limit as usize)
                {
                    let timestamp =
                        i64::try_from(number(&item["added_at"])).map_err(|_| protocol_error())?;
                    rows.push(json!({"episode":self.playable(text(&item["uri"])).await?,"added_at":jiff::Timestamp::from_second(timestamp).map_err(|_|protocol_error())?.to_string()}));
                }
                Ok(page_rows(rows, total, offset, limit))
            }
            ["recommendations"] => {
                let track = q("seed_tracks").split(',').find(|v| !v.is_empty());
                let artist = q("seed_artists").split(',').find(|v| !v.is_empty());
                let uri = if let Some(id) = track {
                    format!("spotify:track:{id}")
                } else if let Some(id) = artist {
                    format!("spotify:artist:{id}")
                } else {
                    return Err(protocol_error());
                };
                let v = self
                    .json(
                        Method::GET,
                        &format!(
                            "/radio-apollo/v3/tracks/{}?count={limit}&autoplay=false",
                            urlencoding::encode(&uri)
                        ),
                        None,
                    )
                    .await?;
                let mut tracks = Vec::new();
                for row in items(&v["tracks"]) {
                    if text(&row["uri"]).starts_with("spotify:track:") {
                        tracks.push(self.playable(text(&row["uri"])).await?);
                    }
                }
                Ok(json!({"tracks":tracks}))
            }
            ["me", "tracks"] => {
                let v = self
                    .operation("fetchLibraryTracks", json!({"offset":offset,"limit":limit}))
                    .await?;
                let c = at(&v, "/me/library/tracks");
                let rows=items(&c["items"]).iter().map(|v|json!({"track":convert(v,"track"),"added_at":at(v,"/addedAt/isoString")})).collect();
                Ok(page_rows(
                    rows,
                    c["totalCount"].as_u64().unwrap_or_default(),
                    offset,
                    limit,
                ))
            }
            ["me", "playlists"] | ["me", "albums"] | ["me", "shows"] | ["me", "following"] => {
                let (filter, kind) = match parts[1] {
                    "playlists" => ("Playlists", "playlist"),
                    "albums" => ("Albums", "album"),
                    "shows" => ("Podcasts & Shows", "show"),
                    _ => ("Artists", "artist"),
                };
                let offset = if kind == "artist" {
                    q("after").parse().unwrap_or(0)
                } else {
                    offset
                };
                let v=self.operation("libraryV3",json!({"filters":[filter],"order":null,"textFilter":"","features":[],"limit":limit,"offset":offset,"flatten":true,"expandedFolders":[],"folderUri":null,"includeFoldersWhenFlattening":false})).await?;
                let c = at(&v, "/me/libraryV3");
                let rows = items(&c["items"])
                    .iter()
                    .map(|v| {
                        if matches!(kind, "album" | "show") {
                            json!({kind:convert(v,kind),"added_at":at(v,"/addedAt/isoString")})
                        } else {
                            convert(v, kind)
                        }
                    })
                    .collect();
                let mut p = page_rows(
                    rows,
                    c["totalCount"].as_u64().unwrap_or_default(),
                    offset,
                    limit,
                );
                if kind == "playlist" {
                    for playlist in p["items"].as_array_mut().ok_or_else(protocol_error)? {
                        self.enrich_playlist(playlist).await?;
                    }
                }
                if kind == "artist" {
                    p["cursors"] = json!({"after":p["next"]});
                    Ok(json!({"artists":p}))
                } else {
                    Ok(p)
                }
            }
            ["me", "top", kind] => {
                let range = match q("time_range") {
                    "long_term" => "LONG_TERM",
                    "medium_term" => "MID_TERM",
                    _ => "SHORT_TERM",
                };
                let input =
                    json!({"offset":offset,"limit":limit,"sortBy":"AFFINITY","timeRange":range});
                let v=self.operation("userTopContent",json!({"includeTopArtists":*kind=="artists","includeTopTracks":*kind=="tracks","topArtistsInput":input,"topTracksInput":input})).await?;
                let field = if *kind == "artists" {
                    "topArtists"
                } else {
                    "topTracks"
                };
                Ok(page(
                    &v["me"]["profile"][field],
                    if *kind == "artists" {
                        "artist"
                    } else {
                        "track"
                    },
                    offset,
                    limit,
                ))
            }
            ["me", "library", "contains"] => {
                let uris: Vec<_> = q("uris").split(',').filter(|uri| !uri.is_empty()).collect();
                let catalogue: Vec<_> = uris
                    .iter()
                    .filter(|uri| !uri.starts_with("spotify:playlist:"))
                    .copied()
                    .collect();
                let roots = if uris.iter().any(|uri| uri.starts_with("spotify:playlist:")) {
                    self.root_properties().await?
                } else {
                    json!({})
                };
                let mut saved = std::collections::HashMap::new();
                if !catalogue.is_empty() {
                    let v = self
                        .operation("areEntitiesInLibrary", json!({"uris":catalogue}))
                        .await?;
                    let lookup = items(&v["lookup"]);
                    if lookup.len() != catalogue.len() {
                        return Err(protocol_error());
                    }
                    for (uri, value) in catalogue.iter().zip(lookup) {
                        saved.insert(*uri, at(value, "/data/saved").as_bool().unwrap_or(false));
                    }
                }
                Ok(json!(
                    uris.iter()
                        .map(|uri| if uri.starts_with("spotify:playlist:") {
                            roots.get(*uri).is_some()
                        } else {
                            saved.get(*uri).copied().unwrap_or(false)
                        })
                        .collect::<Vec<_>>()
                ))
            }
            ["search"] => {
                let v=self.operation("searchDesktop",json!({"searchTerm":q("q"),"offset":offset,"limit":limit,"numberOfTopResults":limit,"includeAudiobooks":false,"includeArtistHasConcertsField":false,"includePreReleases":false,"includeAlbumPreReleases":false,"includeAuthors":false,"includeEpisodeContentRatingsV2":false,"isPrefix":null,"sectionFilters":["GENERIC"],"clientFeatures":[]})).await?;
                let mut result = json!({});
                for (field, native, kind) in [
                    ("tracks", "tracksV2", "track"),
                    ("albums", "albumsV2", "album"),
                    ("artists", "artists", "artist"),
                    ("playlists", "playlists", "playlist"),
                    ("shows", "podcasts", "show"),
                    ("episodes", "episodes", "episode"),
                ] {
                    if q("type").split(',').any(|t| t == kind) {
                        result[field] = page(&v["searchV2"][native], kind, offset, limit);
                    }
                }
                Ok(result)
            }
            _ => Err(protocol_error()),
        }
    }
    async fn root_properties(&self) -> Result<Value> {
        if let Some((time, value)) = self.cache.lock().await.get("rootlist")
            && time.elapsed() < std::time::Duration::from_secs(30)
        {
            return Ok(value.clone());
        }
        let mut result = json!({});
        let mut offset = 0_u32;
        loop {
            let page = self.rootlist(offset, 500).await?;
            let Some(content) = page.contents.as_ref() else {
                break;
            };
            for (index, item) in content.items.iter().enumerate() {
                let uri = item.uri();
                if !uri.starts_with("spotify:playlist:") {
                    continue;
                }
                let public = item
                    .attributes
                    .as_ref()
                    .and_then(|attributes| attributes.public);
                let collaborative = content
                    .meta_items
                    .get(index)
                    .and_then(|meta| meta.attributes.as_ref())
                    .and_then(|attributes| attributes.collaborative);
                result[uri] = json!({"public":public,"collaborative":collaborative});
            }
            if !content.truncated() {
                break;
            }
            if content.items.is_empty() {
                return Err(protocol_error());
            }
            offset = offset
                .checked_add(u32::try_from(content.items.len()).map_err(|_| protocol_error())?)
                .ok_or_else(protocol_error)?;
        }
        self.cache.lock().await.insert(
            "rootlist".into(),
            (std::time::Instant::now(), result.clone()),
        );
        Ok(result)
    }

    async fn enrich_playlist(&self, playlist: &mut Value) -> Result<()> {
        let roots = self.root_properties().await?;
        if let Some(properties) = roots.get(text(&playlist["uri"])) {
            if let Some(public) = properties["public"].as_bool() {
                playlist["public"] = json!(public);
            }
            if let Some(collaborative) = properties["collaborative"].as_bool() {
                playlist["collaborative"] = json!(collaborative);
            }
        }
        Ok(())
    }

    async fn collection_items(&self) -> Result<Vec<Value>> {
        if let Some((time, value)) = self.cache.lock().await.get("collection")
            && time.elapsed() < std::time::Duration::from_secs(30)
        {
            return Ok(items(value).to_vec());
        }
        let username = self.username().await?;
        let mut token = String::new();
        let mut all = Vec::new();
        let mut tokens = std::collections::HashSet::new();
        loop {
            let response=self.json(Method::POST,"/collection/v2/paging",Some(json!({"username":username,"set":"collection","limit":500,"pagination_token":token}))).await?;
            all.extend(
                items(&response["items"])
                    .iter()
                    .filter(|item| !item["is_removed"].as_bool().unwrap_or_default())
                    .cloned(),
            );
            token = text(&response["next_page_token"]).to_owned();
            if token.is_empty() {
                break;
            }
            if !tokens.insert(token.clone()) {
                return Err(protocol_error());
            }
        }
        self.cache
            .lock()
            .await
            .insert("collection".into(), (std::time::Instant::now(), json!(all)));
        Ok(all)
    }

    async fn connect(
        &self,
        method: &Method,
        path: &str,
        query: &[(&str, String)],
        body: Option<&Value>,
    ) -> Result<Value> {
        let q = |name: &str| {
            query
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, v)| v.as_str())
                .unwrap_or_default()
        };
        let cluster = self
            .json(Method::GET, "/connect-state/v1/cluster", None)
            .await?;
        let cluster_received_at = std::time::Instant::now();
        let state = &cluster["player_state"];
        let active = text(&cluster["active_device_id"]);
        // Protobuf JSON omits an empty map when no Connect devices are online.
        let empty_devices = serde_json::Map::new();
        let devices = cluster_devices(&cluster)?.unwrap_or(&empty_devices);
        let device = |id: &str, v: &Value| json!({"id":id,"name":v["name"],"type":text(&v["device_type"]),"is_active":id==active,"is_restricted":!at(v,"/capabilities/is_controllable").as_bool().unwrap_or(true),"supports_volume":!at(v,"/capabilities/disable_volume").as_bool().unwrap_or(false),"volume_percent":number(&v["volume"])*100/65535});
        if *method == Method::GET {
            if path.ends_with("/devices") {
                return Ok(
                    json!({"devices":devices.iter().filter(|(_,v)|v["can_play"].as_bool().unwrap_or(false)).map(|(id,v)|device(id,v)).collect::<Vec<_>>()}),
                );
            }
            // Connect retains the last song after every device disconnects.
            // Do not present that history as a current playback session.
            if !path.ends_with("/queue") && active_cluster_device(&cluster).is_none() {
                return Ok(Value::Null);
            }
            if path.ends_with("/queue") {
                let started = std::time::Instant::now();
                let uris = queue_metadata_uris(state);
                let metadata = self.queue_metadata(&uris).await?;
                log::debug!(
                    "queue loaded: entities={} metadata_ms={}",
                    uris.len(),
                    started.elapsed().as_millis()
                );
                return Ok(queue_from_metadata(state, &metadata));
            }
            let current = if text(at(state, "/track/uri")).is_empty() {
                Value::Null
            } else {
                self.playable(text(at(state, "/track/uri"))).await?
            };
            if current.is_null() {
                return Ok(Value::Null);
            }
            let options = &state["options"];
            let repeat = if options["repeating_track"].as_bool().unwrap_or(false) {
                "track"
            } else if options["repeating_context"].as_bool().unwrap_or(false) {
                "context"
            } else {
                "off"
            };
            // Metadata can take time to load after the cluster arrives. Count
            // that time with a monotonic clock before handing the UI its base.
            let (position, now, playing) =
                connect_position(&cluster, cluster_received_at.elapsed())?;
            return Ok(
                json!({"device":devices.get(active).map(|v|device(active,v)),"repeat_state":repeat,"shuffle_state":options["shuffling_context"].as_bool().unwrap_or(false),"context":{"uri":state["context_uri"],"type":text(&state["context_uri"]).split(':').nth(1).unwrap_or_default()},"timestamp":now,"progress_ms":position,"is_playing":playing,"currently_playing_type":current["type"],"item":current}),
            );
        }
        let body = body.unwrap_or(&Value::Null);
        let target = if !q("device_id").is_empty() {
            q("device_id")
        } else if path == "/me/player" {
            body["device_ids"]
                .get(0)
                .and_then(Value::as_str)
                .unwrap_or(active)
        } else {
            active
        };
        if target.is_empty() {
            return Err(crate::api::ApiError::Status {
                status: 404,
                message: "No active Spotify Connect device".into(),
            });
        }
        let source = self
            .origin
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let source = if source.is_empty() {
            &self.device_id
        } else {
            &source
        };
        let mut command = json!({"logging_params":{"command_id":format!("{:032x}",rand::random::<u128>()),"page_instance_ids":[],"interaction_ids":[]}});
        let endpoint = path.rsplit('/').next().unwrap_or_default();
        match endpoint {
            "volume" => {
                self.json(Method::PUT,&format!("/connect-state/v1/connect/volume/from/{source}/to/{target}"),Some(json!({"volume":q("volume_percent").parse::<u64>().unwrap_or_default().min(100)*65535/100}))).await?;
                return Ok(Value::Null);
            }
            "player" => {
                self.json(Method::POST,&format!("/connect-state/v1/connect/transfer/from/{source}/to/{target}"),Some(json!({"transfer_options":{"restore_paused":if body["play"].as_bool().unwrap_or(false){"resume"}else{"pause"}}}))).await?;
                return Ok(Value::Null);
            }
            "play" => {
                if body.is_null() {
                    command["endpoint"] = json!("resume");
                } else {
                    command["endpoint"] = json!("play");
                    let uri = text(&body["context_uri"]);
                    let tracks: Vec<_> = items(&body["uris"])
                        .iter()
                        .map(|uri| json!({"uri":uri,"metadata":{}}))
                        .collect();
                    command["context"] = if uri.is_empty() {
                        json!({"metadata":{},"pages":[{"tracks":tracks}]})
                    } else {
                        json!({"uri":uri,"url":format!("context://{uri}"),"metadata":{}})
                    };
                    command["play_origin"] =
                        json!({"feature_identifier":"spotifast","device_identifier":source});
                    let mut options = json!({"license":devices.get(target).map(|device|text(&device["license"])).unwrap_or_default(),"player_options_override":{},"initially_paused":false});
                    let mut skip = json!({});
                    if let Some(uri) = body.pointer("/offset/uri").and_then(Value::as_str) {
                        skip["track_uri"] = json!(uri);
                    }
                    if let Some(index) = body.pointer("/offset/position").and_then(Value::as_u64) {
                        skip["track_index"] = json!(index);
                    }
                    if skip.as_object().is_some_and(|skip| !skip.is_empty()) {
                        options["skip_to"] = skip;
                    }
                    if let Some(position) = body.get("position_ms") {
                        options["seek_to"] = position.clone();
                    }
                    command["options"] = options;
                }
            }
            "pause" => command["endpoint"] = json!("pause"),
            "next" => command["endpoint"] = json!("skip_next"),
            "previous" => command["endpoint"] = json!("skip_prev"),
            "seek" => {
                command["endpoint"] = json!("seek_to");
                command["value"] = json!(q("position_ms").parse::<u32>().unwrap_or_default());
                command["position"] = command["value"].clone();
            }
            "shuffle" => {
                command["endpoint"] = json!("set_shuffling_context");
                command["value"] = json!(q("state") == "true");
            }
            "repeat" => {
                command["endpoint"] = json!("set_options");
                command["repeating_context"] = json!(q("state") == "context");
                command["repeating_track"] = json!(q("state") == "track");
            }
            "queue" => {
                command["endpoint"] = json!("add_to_queue");
                command["track"] = json!({"uri":q("uri"),"uid":format!("{:016x}",rand::random::<u64>()),"provider":"queue","metadata":{"is_queued":"true"}});
            }
            _ => return Err(protocol_error()),
        }
        self.json(
            Method::POST,
            &format!("/connect-state/v1/player/command/from/{source}/to/{target}"),
            Some(json!({"command":command})),
        )
        .await?;
        Ok(Value::Null)
    }
    async fn playable(&self, uri: &str) -> Result<Value> {
        let kind = uri.split(':').nth(1).ok_or_else(protocol_error)?;
        match kind {
            "track" => {
                let v = self
                    .operation("getTrack", json!({"uri":uri,"metadata":{}}))
                    .await?;
                Ok(track_shape(&v["trackUnion"]))
            }
            "episode" => {
                let v = self
                    .operation("getEpisodeOrChapter", json!({"uri":uri,"metadata":{}}))
                    .await?;
                Ok(episode_shape(&v["episodeUnionV2"]))
            }
            _ => Err(protocol_error()),
        }
    }
    async fn mutate(
        &self,
        method: &Method,
        path: &str,
        uris: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        self.cache.lock().await.clear();
        let body = body.unwrap_or(&Value::Null);
        let parts: Vec<_> = path.trim_matches('/').split('/').collect();
        match parts.as_slice() {
            ["me", "library"] => {
                let mut other = Vec::new();
                let username = self.username().await?;
                for uri in uris.split(',').filter(|uri| !uri.is_empty()) {
                    if uri.starts_with("spotify:playlist:") {
                        let op = if *method == Method::DELETE {
                            json!({"kind":"REM","rem":{"itemsAsKey":true,"items":[{"uri":uri}]}})
                        } else {
                            json!({"kind":"ADD","add":{"addFirst":true,"items":[{"uri":uri,"attributes":{"formatAttributes":[],"availableSignals":[]}}]}})
                        };
                        self.changes(
                            &format!(
                                "/playlist/v2/user/{}/rootlist/changes",
                                urlencoding::encode(&username)
                            ),
                            op,
                            None,
                        )
                        .await?;
                    } else {
                        other.push(uri);
                    }
                }
                if other.is_empty() {
                    return Ok(Value::Null);
                }
                let uris = other;
                let operation = if *method == Method::DELETE {
                    "removeFromLibrary"
                } else {
                    "addToLibrary"
                };
                self.operation(
                    operation,
                    json!({"libraryItemUris":uris,"interactionId":null}),
                )
                .await?;
                Ok(Value::Null)
            }
            ["me", "playlists"] if *method == Method::POST => {
                let delta = json!({"ops":[{"kind":"UPDATE_LIST_ATTRIBUTES","updateListAttributes":{"newAttributes":{"values":{"name":body["name"],"description":body["description"],"formatAttributes":[],"pictureSize":[]},"noValue":[]}}}]});
                let result = self
                    .json(Method::POST, "/playlist/v2/playlist", Some(delta))
                    .await?;
                let uri = result["uri"].as_str().ok_or_else(protocol_error)?;
                let username = self
                    .authorization
                    .lock()
                    .await
                    .credentials
                    .username
                    .clone()
                    .ok_or_else(protocol_error)?;
                let root = format!(
                    "/playlist/v2/user/{}/rootlist/changes",
                    urlencoding::encode(&username)
                );
                self.changes(&root,json!({"kind":"ADD","add":{"addFirst":true,"items":[{"uri":uri,"attributes":{"public":body["public"],"formatAttributes":[],"availableSignals":[]}}]}}),None).await?;
                let id = uri.rsplit(':').next().ok_or_else(protocol_error)?;
                // The creation result is authoritative while GraphQL catches up.
                Ok(
                    json!({"id":id,"uri":uri,"name":body["name"],"description":body["description"],"public":body["public"],"owner":{"id":username},"tracks":{"total":0}}),
                )
            }
            ["playlists", id] if *method == Method::PUT => {
                if body.get("name").is_some() || body.get("description").is_some() {
                    let mut values = json!({"formatAttributes":[],"pictureSize":[]});
                    for key in ["name", "description"] {
                        if let Some(value) = body.get(key) {
                            values[key] = value.clone();
                        }
                    }
                    self.changes(&format!("/playlist/v2/playlist/{id}/changes"),json!({"kind":"UPDATE_LIST_ATTRIBUTES","updateListAttributes":{"newAttributes":{"values":values,"noValue":[]}}}),None).await?;
                }
                if let Some(public) = body.get("public") {
                    let username = self
                        .authorization
                        .lock()
                        .await
                        .credentials
                        .username
                        .clone()
                        .ok_or_else(protocol_error)?;
                    self.changes(&format!("/playlist/v2/user/{}/rootlist/changes",urlencoding::encode(&username)),json!({"kind":"UPDATE_ITEM_ATTRIBUTES","updateItemAttributes":{"item":{"uri":format!("spotify:playlist:{id}")},"newAttributes":{"values":{"public":public,"formatAttributes":[],"availableSignals":[]},"noValue":[]}}}),None).await?;
                }
                Ok(Value::Null)
            }
            ["playlists", id, "items"] => {
                let mut revision = body["snapshot_id"].as_str().map(str::to_owned);
                let op = if *method == Method::POST {
                    let rows:Vec<_>=items(&body["uris"]).iter().map(|uri|json!({"uri":uri,"attributes":{"timestamp":std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis().to_string(),"formatAttributes":[],"availableSignals":[]}})).collect();
                    let mut add = json!({"items":rows});
                    if let Some(position) = body.get("position") {
                        add["fromIndex"] = position.clone();
                    } else {
                        add["addLast"] = json!(true);
                    }
                    json!({"kind":"ADD","add":add})
                } else if *method == Method::DELETE {
                    json!({"kind":"REM","rem":{"itemsAsKey":true,"items":body["items"]}})
                } else {
                    json!({"kind":"MOV","mov":{"fromIndex":body["range_start"],"toIndex":body["insert_before"],"length":body["range_length"],"items":[]}})
                };
                if revision.is_none() && (*method == Method::PUT || body.get("position").is_some())
                {
                    use base64::Engine as _;
                    use protobuf::Message as _;
                    let bytes = self
                        .get(&format!(
                            "/playlist/v2/playlist/{id}?decorate=revision&from=0&length=0"
                        ))
                        .await?;
                    let p=librespot_protocol::playlist4_external::SelectedListContent::parse_from_bytes(&bytes).map_err(|_|protocol_error())?;
                    revision = Some(base64::engine::general_purpose::STANDARD.encode(p.revision()));
                }
                self.changes(&format!("/playlist/v2/playlist/{id}/changes"), op, revision)
                    .await
            }
            _ => Err(protocol_error()),
        }
    }
    async fn changes(&self, path: &str, op: Value, revision: Option<String>) -> Result<Value> {
        let mut body = json!({"deltas":[{"ops":[op]}],"wantResultingRevisions":false,"wantSyncResult":false,"nonces":[]});
        if let Some(revision) = revision {
            body["baseRevision"] = json!(revision);
        }
        let result = self.json(Method::POST, path, Some(body)).await?;
        Ok(json!({"snapshot_id":result["revision"]}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artist_overview_fills_the_page_fields() {
        let a = json!({
            "uri": "spotify:artist:a1",
            "profile": {
                "name": "Bonobo",
                "biography": {"text": "Simon &amp; friends. <a href=\"spotify:artist:x\">Link</a> &#39;ok&#39;\nEnd"},
                "genres": {"items": [{"name": "downtempo"}, {"name": "electronica"}]},
                "pinnedItem": {
                    "comment": "My new <b>album</b>",
                    "type": "ALBUM",
                    "itemV2": {"data": {"uri": "spotify:album:p1", "name": "Fragments", "coverArt": {"sources": [{"url": "https://i/p", "width": 300, "height": 300}]}}}
                }
            },
            "stats": {"followers": 10, "monthlyListeners": 4200000, "worldRank": 321},
            "visuals": {
                "avatarImage": {"sources": [{"url": "https://i/a"}]},
                "headerImage": {"sources": [{"url": "https://i/h", "width": 2660, "height": 1000}]}
            },
            "relatedContent": {
                "appearsOn": {"items": [{"releases": {"items": [{"uri": "spotify:album:c1", "name": "Comp", "coverArt": {"sources": []}}]}}]},
                "discoveredOnV2": {"items": [
                    {"data": {"__typename": "Playlist", "uri": "spotify:playlist:d1", "name": "Chill"}},
                    {"data": {"__typename": "NotFound"}}
                ]},
                "featuringV2": {"items": [{"data": {"__typename": "Playlist", "uri": "spotify:playlist:f1", "name": "This Is"}}]}
            },
            "goods": {"events": {"concerts": {"items": [
                {"uri": "spotify:concert:1", "title": "Tour", "date": {"isoString": "2026-11-01T20:00:00Z"}, "venue": {"name": "Hall", "location": {"name": "Berlin"}}}
            ]}}}
        });
        let shaped = artist_overview_shape(&a);
        assert_eq!(shaped["monthly_listeners"], 4_200_000);
        assert_eq!(shaped["world_rank"], 321);
        assert_eq!(shaped["biography"], "Simon & friends. Link 'ok'\nEnd");
        assert_eq!(shaped["genres"], json!(["downtempo", "electronica"]));
        assert_eq!(shaped["header_images"][0]["url"], "https://i/h");
        assert_eq!(shaped["pick"]["uri"], "spotify:album:p1");
        assert_eq!(shaped["pick"]["title"], "Fragments");
        assert_eq!(shaped["pick"]["subtitle"], "Album");
        assert_eq!(shaped["pick"]["comment"], "My new album");
        assert_eq!(shaped["pick"]["images"][0]["url"], "https://i/p");
        assert_eq!(shaped["appears_on"][0]["id"], "c1");
        assert_eq!(shaped["discovered_on"].as_array().unwrap().len(), 1);
        assert_eq!(shaped["featuring"][0]["id"], "f1");
        assert_eq!(shaped["concerts"][0]["venue"], "Hall");
        assert_eq!(shaped["concerts"][0]["city"], "Berlin");
        assert_eq!(shaped["concerts"][0]["date"], "2026-11-01T20:00:00Z");
        let artist: crate::api::models::Artist = serde_json::from_value(shaped).unwrap();
        assert_eq!(artist.monthly_listeners, Some(4_200_000));
        assert_eq!(
            artist.pick.unwrap().comment.as_deref(),
            Some("My new album")
        );
        assert_eq!(artist.appears_on.len(), 1);
        assert_eq!(artist.discovered_on.len(), 1);
        assert_eq!(artist.concerts.len(), 1);
    }

    #[test]
    fn artist_overview_tolerates_missing_data() {
        let shaped =
            artist_overview_shape(&json!({"uri": "spotify:artist:a1", "profile": {"name": "X"}}));
        let artist: crate::api::models::Artist = serde_json::from_value(shaped).unwrap();
        assert_eq!(artist.name, "X");
        assert_eq!(artist.monthly_listeners, None);
        assert_eq!(artist.world_rank, None);
        assert_eq!(artist.biography, None);
        assert!(artist.pick.is_none());
        assert!(artist.genres.is_empty());
        assert!(artist.header_images.is_empty());
        assert!(artist.appears_on.is_empty() && artist.discovered_on.is_empty());
        assert!(artist.featuring.is_empty() && artist.concerts.is_empty());
        assert_eq!(plain_text("a &unknown; b & c"), "a &unknown; b & c");
    }

    #[test]
    fn more_by_artist_reads_nested_releases_and_skips_current() {
        let release = |id: &str| {
            json!({"id": id, "uri": format!("spotify:album:{id}"), "name": id,
                "date": {"year": 2020}, "type": "ALBUM",
                "coverArt": {"sources": [{"url": "https://i/x", "width": 300, "height": 300}]}})
        };
        let mut releases: Vec<Value> = (0..14).map(|n| release(&format!("r{n}"))).collect();
        releases.insert(1, release("self"));
        releases.insert(2, release("r0"));
        let album = json!({"uri": "spotify:album:self", "moreAlbumsByArtist": {"items": [
            {"discography": {"popularReleasesAlbums": {"items": releases}}}
        ]}});
        let more = more_by_artist(&album);
        assert_eq!(more.len(), 10);
        assert_eq!(more[0]["uri"], "spotify:album:r0");
        assert!(more.iter().all(|a| a["uri"] != "spotify:album:self"));
        let unique: std::collections::HashSet<_> = more.iter().map(|a| a["uri"].clone()).collect();
        assert_eq!(unique.len(), more.len());
        let parsed: crate::api::models::Album =
            serde_json::from_value(json!({"id": "a", "more_by_artist": more})).unwrap();
        assert_eq!(parsed.more_by_artist.len(), 10);
        assert_eq!(parsed.more_by_artist[0].year(), Some("2020"));
    }

    #[test]
    fn more_by_artist_is_empty_when_the_response_has_none() {
        assert!(more_by_artist(&json!({"uri": "spotify:album:a"})).is_empty());
        assert!(more_by_artist(&json!({"moreAlbumsByArtist": {"items": [{}]}})).is_empty());
        assert!(more_by_artist(&json!({"moreAlbumsByArtist": null})).is_empty());
    }

    #[test]
    fn album_reads_tracks_v2_and_falls_back_to_tracks() {
        let row = |id: &str| {
            json!({"track": {"uri": format!("spotify:track:{id}"), "name": id,
                "duration": {"totalMilliseconds": 1000}, "playability": {"playable": true}}})
        };
        let current = json!({"uri": "spotify:album:a", "name": "A",
            "tracksV2": {"totalCount": 2, "items": [row("t1"), row("t2")]}});
        assert_eq!(album_shape(&current)["total_tracks"], 2);
        let tracks = page(album_track_list(&current), "track", 0, 50);
        assert_eq!(tracks["total"], 2);
        assert_eq!(tracks["items"][1]["uri"], "spotify:track:t2");
        let parsed: crate::api::models::Page<crate::api::models::Track> =
            serde_json::from_value(tracks).unwrap();
        assert_eq!(parsed.items[0].id.as_deref(), Some("t1"));

        let older =
            json!({"uri": "spotify:album:b", "tracks": {"totalCount": 1, "items": [row("t3")]}});
        assert_eq!(album_shape(&older)["total_tracks"], 1);
        assert_eq!(
            page(album_track_list(&older), "track", 0, 50)["items"][0]["uri"],
            "spotify:track:t3"
        );
    }

    #[test]
    fn connect_position_uses_only_spotify_time_and_monotonic_elapsed() {
        // The same position must be shown regardless of the date or offset
        // of the computer's wall clock, which is deliberately not an input.
        for timestamp in [1_000_000_u64, 1_800_000_000_000] {
            let cluster = json!({
                "server_timestamp_ms": (timestamp + 10_000).to_string(),
                "player_state": {
                    "timestamp": timestamp.to_string(),
                    "position_as_of_timestamp": "60000",
                    "duration": "180000", "is_playing": true
                }
            });
            assert_eq!(
                connect_position(&cluster, std::time::Duration::from_millis(1_250)).unwrap(),
                (71_250, timestamp + 11_250, true)
            );
        }
    }

    #[test]
    fn connect_position_does_not_advance_paused_playback() {
        for (is_playing, is_paused) in [(true, true), (false, false)] {
            let cluster = json!({
                "server_timestamp_ms": 1_010_000,
                "player_state": {
                    "timestamp": 1_000_000, "position_as_of_timestamp": 60_000,
                    "duration": 180_000, "is_playing": is_playing, "is_paused": is_paused
                }
            });
            assert_eq!(
                connect_position(&cluster, std::time::Duration::from_secs(5)).unwrap(),
                (60_000, 1_015_000, false)
            );
        }
    }

    #[test]
    fn connect_position_bounds_elapsed_time_and_duration() {
        let mut cluster = json!({
            "server_timestamp_ms": 1_000_000,
            "player_state": {
                "timestamp": 1_005_000, "position_as_of_timestamp": 60_000,
                "duration": 180_000, "is_playing": true
            }
        });
        assert_eq!(
            connect_position(&cluster, std::time::Duration::ZERO)
                .unwrap()
                .0,
            60_000
        );
        cluster["server_timestamp_ms"] = json!(u64::MAX);
        assert_eq!(
            connect_position(&cluster, std::time::Duration::MAX).unwrap(),
            (180_000, u64::MAX, true)
        );
    }

    #[test]
    fn connect_position_requires_valid_timestamps_only_while_playing() {
        let valid = json!({
            "server_timestamp_ms": 1_010_000,
            "player_state": {
                "timestamp": 1_000_000, "position_as_of_timestamp": 60_000,
                "duration": 180_000, "is_playing": true
            }
        });
        for pointer in ["/server_timestamp_ms", "/player_state/timestamp"] {
            for missing in [Value::Null, json!(0), json!("invalid"), json!(-1)] {
                let mut cluster = valid.clone();
                *cluster.pointer_mut(pointer).unwrap() = missing;
                assert!(connect_position(&cluster, std::time::Duration::ZERO).is_err());
                cluster["player_state"]["is_paused"] = json!(true);
                assert_eq!(
                    connect_position(&cluster, std::time::Duration::ZERO)
                        .unwrap()
                        .0,
                    60_000
                );
            }
        }
    }

    #[test]
    fn native_radio_keeps_the_seed_first_and_deduplicates_all_pages() {
        use base64::Engine as _;
        let seed = "spotify:track:4uLU6hMCjMI75M1A2tKUQC";
        let other = "spotify:track:6rqhFgbbKwnb9MLmUQDhG6";
        let gid =
            librespot_core::spotify_id::SpotifyId::from_base62("6rqhFgbbKwnb9MLmUQDhG6").unwrap();
        let context = json!({"pages":[{"tracks":[
            {"gid":base64::engine::general_purpose::STANDARD.encode(gid.to_raw())},
            {"uri":seed}, {"uri":"spotify:episode:4uLU6hMCjMI75M1A2tKUQC"}
        ]},{"tracks":[{"uri":other},{"uri":"invalid"}]}]});
        assert_eq!(radio_uris(&context, seed).unwrap(), [seed, other]);
        assert_eq!(radio_uris(&json!({"pages":[]}), seed).unwrap(), [seed]);
        assert_eq!(
            radio_uris(&context, "spotify:artist:4uLU6hMCjMI75M1A2tKUQC").unwrap(),
            [other, seed]
        );
    }

    #[test]
    fn native_radio_rejects_unsupported_or_empty_non_song_contexts() {
        let seed = "spotify:artist:4uLU6hMCjMI75M1A2tKUQC";
        for context in [Value::Null, json!({}), json!({"pages":[]})] {
            assert!(radio_uris(&context, seed).is_err());
        }
    }

    #[test]
    fn batched_radio_keeps_resolver_order_with_relinking_and_unavailable_tracks() {
        use crate::api::models::Track;
        use librespot_protocol::entity_extension_data::EntityExtensionData;
        use librespot_protocol::extended_metadata::{
            BatchedExtensionResponse, EntityExtensionDataArray,
        };
        use librespot_protocol::extension_kind::ExtensionKind;
        use protobuf::{EnumOrUnknown, Message as _, MessageField};
        let seed = "spotify:track:4uLU6hMCjMI75M1A2tKUQC";
        let gone = "spotify:track:6rqhFgbbKwnb9MLmUQDhG6";
        let other = "spotify:track:3n3Ppam7vgaVa1iaRUc9Lp";
        let uris = radio_uris(
            &json!({"pages":[{"tracks":[
                {"uri":other}, {"uri":gone}, {"uri":seed}
            ]}]}),
            seed,
        )
        .unwrap();
        let parsed: Vec<_> = uris
            .iter()
            .map(|uri| librespot_core::SpotifyUri::from_uri(uri).unwrap())
            .collect();
        let (request, asked) = crate::session_reads::batch(parsed.iter());
        assert_eq!(request.entity_request.len(), 3);
        let mut array = EntityExtensionDataArray {
            extension_kind: EnumOrUnknown::new(ExtensionKind::TRACK_V4),
            ..Default::default()
        };
        // Deliberately answer out of order, with a different playable ID than
        // the requested URI. Cache keys and row ordering must use the request.
        for (uri, name, status) in [(gone, "", 451), (other, "Other", 200), (seed, "Seed", 200)] {
            let mut track = librespot_protocol::metadata::Track::new();
            track.set_gid(vec![0x02; 16]);
            track.set_name(name.into());
            track.album.mut_or_insert_default().set_gid(vec![0x03; 16]);
            let mut data = EntityExtensionData {
                entity_uri: uri.into(),
                ..Default::default()
            };
            data.header.mut_or_insert_default().status_code = status;
            if status == 200 {
                data.extension_data = MessageField::some(protobuf::well_known_types::any::Any {
                    value: track.write_to_bytes().unwrap(),
                    ..Default::default()
                });
            }
            array.extension_data.push(data);
        }
        let response = BatchedExtensionResponse {
            extended_metadata: vec![array],
            ..Default::default()
        };
        let tracks: std::collections::HashMap<_, _> =
            crate::session_reads::answers(&asked, response)
                .unwrap()
                .into_iter()
                .map(|(uri, item)| match item {
                    crate::api::models::PlayableItem::Track(track) => (uri, track),
                    _ => panic!("radio requested only tracks"),
                })
                .collect();
        // The bounded cache holds serialized metadata, never the station mix.
        let cached: std::collections::HashMap<String, Track> =
            serde_json::from_value(json!(tracks)).unwrap();
        let tracks = radio_tracks(&uris, cached);
        assert_eq!(
            tracks
                .iter()
                .map(|track| track.name.as_str())
                .collect::<Vec<_>>(),
            ["Seed", "Other"]
        );
        assert_ne!(tracks[0].uri, seed);
    }

    fn queue_test_uris(count: u8) -> Vec<String> {
        (1..=count)
            .map(|index| {
                let id = librespot_core::spotify_id::SpotifyId::from_raw(&[index; 16]).unwrap();
                format!("spotify:track:{}", id.to_base62().unwrap())
            })
            .collect()
    }

    fn queue_test_metadata(uris: &[String]) -> Vec<u8> {
        use librespot_core::SpotifyUri;
        use librespot_protocol::entity_extension_data::EntityExtensionData;
        use librespot_protocol::extended_metadata::{
            BatchedExtensionResponse, EntityExtensionDataArray,
        };
        use librespot_protocol::extension_kind::ExtensionKind;
        use protobuf::{EnumOrUnknown, Message as _};
        let mut response = BatchedExtensionResponse::new();
        // Answer backwards to catch accidentally using the response's order.
        for uri in uris.iter().rev() {
            let (kind, bytes) = match SpotifyUri::from_uri(uri).unwrap() {
                SpotifyUri::Track { id } => {
                    let mut track = librespot_protocol::metadata::Track::new();
                    track.set_gid(id.to_raw().to_vec());
                    track.set_name(uri.clone());
                    track.album.mut_or_insert_default().set_gid(vec![3; 16]);
                    (ExtensionKind::TRACK_V4, track.write_to_bytes().unwrap())
                }
                SpotifyUri::Episode { id } => {
                    let mut episode = librespot_protocol::metadata::Episode::new();
                    episode.set_gid(id.to_raw().to_vec());
                    episode.set_name(uri.clone());
                    (ExtensionKind::EPISODE_V4, episode.write_to_bytes().unwrap())
                }
                _ => panic!("only tracks and episodes have queue metadata"),
            };
            let mut data = EntityExtensionData {
                entity_uri: uri.clone(),
                ..Default::default()
            };
            data.header.mut_or_insert_default().status_code = 200;
            data.extension_data.mut_or_insert_default().value = bytes;
            response.extended_metadata.push(EntityExtensionDataArray {
                extension_kind: EnumOrUnknown::new(kind),
                extension_data: vec![data],
                ..Default::default()
            });
        }
        response.write_to_bytes().unwrap()
    }

    /// Only dummy credentials and a loopback HTTP server, never an account.
    async fn queue_test_client(
        responses: Vec<(u16, Vec<u8>)>,
    ) -> (
        std::sync::Arc<Client>,
        tokio::task::JoinHandle<Vec<librespot_protocol::extended_metadata::BatchedEntityRequest>>,
    ) {
        use protobuf::Message as _;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = Client::new(
            crate::http::Http::new(reqwest::Client::builder().no_proxy().build().unwrap()),
            librespot_core::authentication::Credentials::with_access_token("test"),
        );
        {
            let mut auth = client.authorization.lock().await;
            auth.base_url = format!("http://{}", listener.local_addr().unwrap());
            auth.access_token = "test".into();
            auth.client_token = "test".into();
            auth.expires = std::time::Instant::now() + std::time::Duration::from_secs(60);
        }
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (status, body) in responses {
                let (mut socket, _) =
                    tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                        .await
                        .unwrap()
                        .unwrap();
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).await.unwrap();
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header).unwrap();
                assert!(header.starts_with("POST /extended-metadata/v0/extended-metadata "));
                let length: usize = header
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .unwrap();
                let mut request = vec![0; length];
                socket.read_exact(&mut request).await.unwrap();
                requests.push(
                    librespot_protocol::extended_metadata::BatchedEntityRequest::parse_from_bytes(
                        &request,
                    )
                    .unwrap(),
                );
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                socket.write_all(&body).await.unwrap();
            }
            requests
        });
        (client, server)
    }

    #[tokio::test]
    async fn queue_uses_one_metadata_request_and_reuses_it_after_reordering() {
        let mut uris = queue_test_uris(30);
        uris.push(uris[0].replace("spotify:track:", "spotify:episode:"));
        let (client, server) = queue_test_client(vec![(200, queue_test_metadata(&uris))]).await;
        let mut state = json!({"track":{"uri":uris[0]},"next_tracks":
            uris.iter().chain(uris.iter().take(1)).map(|uri| json!({"uri":uri})).collect::<Vec<_>>()});
        let metadata = client
            .queue_metadata(&queue_metadata_uris(&state))
            .await
            .unwrap();
        let queue: crate::api::models::Queue =
            serde_json::from_value(queue_from_metadata(&state, &metadata)).unwrap();
        assert_eq!(queue.currently_playing.unwrap().uri(), uris[0]);
        assert_eq!(queue.queue.len(), 32, "manual duplicates remain repeated");
        assert_eq!(queue.queue[30].uri(), uris[30], "episodes remain playable");
        assert_eq!(queue.queue[31].uri(), uris[0]);
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 1, "31 cold entities need one HTTP request");
        assert_eq!(requests[0].entity_request.len(), 31);

        state["next_tracks"].as_array_mut().unwrap().reverse();
        // The server is closed: this succeeds only if the metadata is cached.
        let cached = client
            .queue_metadata(&queue_metadata_uris(&state))
            .await
            .unwrap();
        let queue: crate::api::models::Queue =
            serde_json::from_value(queue_from_metadata(&state, &cached)).unwrap();
        let expected: Vec<_> = state["next_tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["uri"].as_str().unwrap())
            .collect();
        assert_eq!(
            queue
                .queue
                .iter()
                .map(|item| item.uri())
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[tokio::test]
    async fn queue_batches_are_bounded_and_failed_reads_stop_and_can_retry() {
        let uris = queue_test_uris(101);
        let refs: Vec<_> = uris.iter().map(String::as_str).collect();
        let (client, server) = queue_test_client(vec![
            (500, Vec::new()),
            (200, queue_test_metadata(&uris[..100])),
            (200, queue_test_metadata(&uris[100..])),
        ])
        .await;
        assert!(client.queue_metadata(&refs).await.is_err());
        assert_eq!(client.queue_metadata(&refs).await.unwrap().len(), 101);
        let requests = server.await.unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|request| request.entity_request.len())
                .collect::<Vec<_>>(),
            [100, 100, 1]
        );
    }

    #[tokio::test]
    async fn queue_does_not_cache_incomplete_metadata() {
        let uris = queue_test_uris(2);
        let refs: Vec<_> = uris.iter().map(String::as_str).collect();
        let (client, server) = queue_test_client(vec![
            (200, queue_test_metadata(&uris[..1])),
            (200, queue_test_metadata(&uris)),
        ])
        .await;
        assert!(client.queue_metadata(&refs).await.is_err());
        assert_eq!(client.queue_metadata(&refs).await.unwrap().len(), 2);
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn rate_limited_queue_does_not_request_later_batches() {
        let uris = queue_test_uris(101);
        let refs: Vec<_> = uris.iter().map(String::as_str).collect();
        let (client, server) = queue_test_client(vec![(429, Vec::new())]).await;
        assert!(matches!(
            client.queue_metadata(&refs).await,
            Err(crate::api::ApiError::RateLimited)
        ));
        assert_eq!(server.await.unwrap().len(), 1);
    }

    #[test]
    fn queue_keeps_requested_order_and_duplicates_when_a_release_is_substituted() {
        let state = json!({"track":{"uri":"original"},"next_tracks":[
            {"uri":"other"}, {"uri":"original"}, {"uri":"gone"}, {"uri":"original"}
        ]});
        let metadata = std::collections::HashMap::from([
            ("original".into(), json!({"uri":"replacement"})),
            ("other".into(), json!({"uri":"other"})),
        ]);
        assert_eq!(
            queue_from_metadata(&state, &metadata),
            json!({
                "currently_playing":{"uri":"replacement"},
                "queue":[{"uri":"other"},{"uri":"replacement"},{"uri":"replacement"}]
            })
        );
    }

    #[tokio::test]
    async fn empty_queue_does_not_fetch_metadata() {
        let (client, server) = queue_test_client(Vec::new()).await;
        let metadata = client.queue_metadata(&[]).await.unwrap();
        assert_eq!(
            queue_from_metadata(&json!({}), &metadata),
            json!({"currently_playing":null,"queue":[]})
        );
        assert!(server.await.unwrap().is_empty());
    }

    #[test]
    fn queue_metadata_deduplicates_current_and_next_without_fetching_local_files() {
        let state = json!({"track":{"uri":"spotify:track:a"}, "next_tracks":[
            {"uri":"spotify:track:a"}, {"uri":"spotify:episode:b"},
            {"uri":"spotify:local:file"}, {"uri":"spotify:track:a"}
        ]});
        assert_eq!(
            queue_metadata_uris(&state),
            ["spotify:track:a", "spotify:episode:b"]
        );
    }
    #[test]
    fn connect_without_online_devices_accepts_the_omitted_map() {
        // Shape observed after the local Connect engine stops for offline audio.
        let cluster = json!({
            "need_full_player_state": false,
            "needs_local_devices": false,
            "needs_state_updates": false,
            "player_state": {},
            "server_timestamp_ms": 0,
            "timestamp": 0
        });
        assert!(cluster_devices(&cluster).unwrap().is_none());
        assert!(active_cluster_device(&cluster).is_none());
        assert!(
            cluster_devices(&json!({"devices": {}}))
                .unwrap()
                .unwrap()
                .is_empty()
        );
        let online = json!({"devices": {"remote": {"can_play": true}}});
        assert!(
            cluster_devices(&online)
                .unwrap()
                .unwrap()
                .contains_key("remote")
        );
    }

    #[test]
    fn malformed_connect_device_maps_still_report_a_protocol_error() {
        for cluster in [
            Value::Null,
            json!([]),
            json!({"devices": []}),
            json!({"devices": null}),
            json!({"devices": "invalid"}),
        ] {
            assert!(cluster_devices(&cluster).is_err(), "{cluster}");
        }
    }

    #[test]
    fn remembered_song_without_a_registered_active_device_is_not_playback() {
        for active in [Value::Null, json!(""), json!("gone")] {
            let cluster = json!({
                "active_device_id": active,
                "devices": {"available": {"can_play": true}},
                "player_state": {"track": {"uri": "spotify:track:old"}}
            });
            assert!(active_cluster_device(&cluster).is_none());
        }
        assert!(
            active_cluster_device(&json!({
                "active_device_id": "gone", "devices": {"gone": null}
            }))
            .is_none()
        );
    }

    #[test]
    fn paused_active_device_remains_a_playback_session() {
        let cluster = json!({
            "active_device_id": "remote", "devices": {"remote": {"can_play": true}},
            "player_state": {"is_playing": true, "is_paused": true}
        });
        assert_eq!(active_cluster_device(&cluster).unwrap().0, "remote");
    }
    #[test]
    fn unavailable_tracks_keep_their_positions() {
        let p = page(
            &json!({"items":[{"track":{"data":{"uri":"spotify:track:one","name":"First"}}},{"track":{"data":{"__typename":"NotFound"}}},{"track":{"data":{"uri":"spotify:track:three","name":"Third"}}}],"totalCount":3}),
            "track",
            0,
            3,
        );
        assert_eq!(p["items"].as_array().unwrap().len(), 3);
        assert_eq!(p["items"][2]["uri"], "spotify:track:three");
        assert_eq!(p["items"][1]["is_playable"], false);
    }
    #[test]
    fn playlist_track_duration_and_uri_decode_into_typed_rows() {
        let value = convert(
            &json!({"itemV2":{"data":{"__typename":"Track","uri":"spotify:track:id","name":"Track","trackDuration":{"totalMilliseconds":1234},"artists":{"items":[]},"playability":{"playable":true}}}}),
            "track",
        );
        let track: crate::api::models::Track = serde_json::from_value(value).unwrap();
        assert_eq!(track.duration_ms, 1234);
        assert_eq!(track.uri, "spotify:track:id");
        assert_eq!(track.is_playable, Some(true));
    }
    #[test]
    fn null_slot_decodes_to_an_unavailable_typed_track() {
        let track: crate::api::models::Track =
            serde_json::from_value(track_shape(&Value::Null)).unwrap();
        assert_eq!(track.is_playable, Some(false));
        assert!(track.uri.is_empty());
    }
    #[test]
    fn artist_top_tracks_preserve_exact_stream_counts() {
        for (native, expected) in [
            (json!("12345678901"), Some(12_345_678_901)),
            (json!(7654321), Some(7_654_321)),
            (json!("0"), Some(0)),
            (json!(u64::MAX.to_string()), Some(u64::MAX)),
            (Value::Null, None),
            (json!(""), None),
            (json!("unknown"), None),
            (json!("-1"), None),
            (json!(1.5), None),
        ] {
            let track: crate::api::models::Track = serde_json::from_value(convert(
                &json!({"uid":"row", "track":{"uri":"spotify:track:one", "name":"Song", "playcount":native}}),
                "track",
            )).unwrap();
            assert_eq!(track.play_count, expected);
        }
        let old: crate::api::models::Track =
            serde_json::from_value(json!({"name":"Old cached song", "popularity":99})).unwrap();
        assert_eq!(old.play_count, None);
        assert!(
            serde_json::to_value(old)
                .unwrap()
                .get("play_count")
                .is_none()
        );
    }
    #[test]
    fn pagination_keeps_native_offsets_and_totals() {
        let p: crate::api::models::Page<crate::api::models::Track> =
            serde_json::from_value(page_rows(vec![json!({})], 121, 50, 50)).unwrap();
        assert_eq!(p.next_offset(), Some(100));
        let last: crate::api::models::Page<crate::api::models::Track> =
            serde_json::from_value(page_rows(vec![json!({})], 121, 100, 50)).unwrap();
        assert_eq!(last.next_offset(), None);
    }

    #[test]
    fn wrappers_retain_missing_native_uri() {
        assert_eq!(
            convert(
                &json!({"track":{"_uri":"spotify:track:one","data":{"name":"Song"}}}),
                "track"
            )["uri"],
            "spotify:track:one"
        );
    }
}
