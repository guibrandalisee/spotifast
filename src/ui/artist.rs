//! The artist page.

use std::sync::Arc;

use crate::api::models::{Album, Artist, ArtistPick, PlayableItem, Playlist, pick_image};
use crate::app::App;
use crate::i18n::{gettext, ngettext, pgettext};
use crate::model::{Action, DiscographyFilter, Loadable, Page, RowContext};
use crate::theme::{self, Icon};
use crate::util;

use super::collection::{Hero, hero, hero_images};
use super::widgets::{self, TrackRow};

pub fn show(app: &mut App, ui: &mut egui::Ui, id: &str) {
    if !app.artist_pages.contains_key(id) {
        app.ensure_loaded(Page::Artist(id.to_string()));
    }
    let Some(page) = app.artist_pages.remove(id) else {
        return;
    };
    let preview =
        super::loading_preview(ui.ctx(), id, &page.artist, || app.known_artist(id).cloned());
    let palette = app.palette;
    let locale = app.locale;
    match &page.artist {
        Loadable::Loaded(artist) => {
            banner(app, ui, artist);
            artist_hero(app, ui, artist, preview.as_deref());
            artist_actions(app, ui, artist);
            if let Some(pick) = &artist.pick {
                pick_card(app, ui, pick);
            }

            // Popular.
            theme::section_title(ui, &palette, &gettext(locale, "Popular"));
            ui.add_space(4.0);
            match &page.top_tracks {
                Loadable::Loaded(tracks) if !tracks.is_empty() => {
                    let uris: Arc<[String]> = tracks
                        .iter()
                        .map(|track| track.uri.clone())
                        .collect::<Vec<_>>()
                        .into();
                    let context = RowContext::Uris(Arc::clone(&uris));
                    let items: Vec<PlayableItem> =
                        tracks.iter().cloned().map(PlayableItem::Track).collect();
                    let limit = if page.show_all_top { items.len() } else { 5 };
                    for (index, item) in items.iter().take(limit).enumerate() {
                        widgets::track_row(
                            ui,
                            app,
                            TrackRow {
                                index,
                                number: Some(index + 1),
                                item,
                                context: &context,
                                show_cover: !app.settings.tracklist_compact,
                                show_album: false,
                                show_play_count: true,
                                show_release_date: true,
                                added_at: None,
                                added_by: None,
                                show_added_by: false,
                                compact: false,
                                thin: app.settings.tracklist_compact,
                                shift: 0.0,
                                picked: false,
                                picked_songs: &[],
                            },
                        );
                    }
                    if items.len() > 5 {
                        ui.add_space(6.0);
                        if theme::soft_button(
                            ui,
                            &palette,
                            None,
                            &if page.show_all_top {
                                gettext(locale, "Show less")
                            } else {
                                gettext(locale, "See more")
                            },
                            false,
                        )
                        .clicked()
                        {
                            app.actions.push(Action::ToggleShowAllTop(id.to_string()));
                        }
                    }
                }
                Loadable::Loaded(_) => {
                    theme::subtle(ui, &palette, &gettext(locale, "No popular songs to show."));
                }
                Loadable::Loading | Loadable::NotLoaded => {
                    widgets::loading_row(ui, &palette, app.locale)
                }
                Loadable::Failed(error) => {
                    let error = error.clone();
                    widgets::error_row(ui, app, &error, None);
                }
            }
            ui.add_space(20.0);

            // Discography.
            theme::section_title(ui, &palette, &gettext(locale, "Discography"));
            ui.add_space(6.0);
            let labels: Vec<_> = DiscographyFilter::ALL
                .iter()
                .map(|f| (*f, f.label(locale)))
                .collect();
            let options: Vec<(DiscographyFilter, &str)> = labels
                .iter()
                .map(|(filter, label)| (*filter, label.as_ref()))
                .collect();
            if let Some(filter) = widgets::chips(ui, &palette, &options, page.filter) {
                app.actions.push(Action::SetDiscographyFilter {
                    artist_id: id.to_string(),
                    filter,
                });
            }
            ui.add_space(10.0);
            match page.albums.get(page.filter.groups()) {
                Some(list) => {
                    let mut seen = std::collections::HashSet::new();
                    let albums: Vec<_> = list
                        .items
                        .iter()
                        .filter(|album| seen.insert(album.name.to_lowercase()))
                        .collect();
                    widgets::grid(ui, |ui| {
                        for album in &albums {
                            let subtitle = format!(
                                "{} • {}",
                                album.year().unwrap_or(""),
                                app.album_kind_label(album)
                            );
                            let playing_here = app.playing_context_uri().as_deref()
                                == Some(album.uri.as_str())
                                && app.believed_playing();
                            let card = widgets::card(
                                ui,
                                app,
                                pick_image(&album.images, 640),
                                &album.name,
                                subtitle.trim_start_matches(" • "),
                                widgets::CardCover::square(playing_here),
                            );
                            if card.play {
                                if playing_here {
                                    app.actions.push(Action::TogglePlay);
                                } else {
                                    app.actions.push(Action::PlayContext {
                                        uri: album.uri.clone(),
                                        offset_uri: None,
                                        offset_index: None,
                                    });
                                }
                            }
                            if card.clicked {
                                app.actions
                                    .push(Action::Open(Page::Album(album.id.clone())));
                            }
                            egui::Popup::context_menu(&card.response)
                                .id(ui.make_persistent_id(("discography-menu", &album.uri)))
                                .frame(widgets::menu_frame(&palette))
                                .show(|ui| {
                                    widgets::context_menu_items(
                                        ui,
                                        app,
                                        &album.uri,
                                        &album.name,
                                        None,
                                    )
                                });
                        }
                    });
                    if list.loading {
                        widgets::loading_row(ui, &palette, app.locale);
                    } else if let Some(error) = &list.error {
                        let error = error.clone();
                        widgets::error_row(ui, app, &error, None);
                    } else if list.items.is_empty() {
                        theme::subtle(ui, &palette, &gettext(locale, "Nothing in this category."));
                    } else if list.can_load_more() {
                        ui.add_space(8.0);
                        if theme::soft_button(
                            ui,
                            &palette,
                            None,
                            &gettext(locale, "Load more"),
                            false,
                        )
                        .clicked()
                        {
                            app.actions
                                .push(Action::LoadMoreArtistAlbums(id.to_string()));
                        }
                    }
                }
                None => widgets::loading_row(ui, &palette, app.locale),
            }
            ui.add_space(20.0);

            // Appears on.
            if !artist.appears_on.is_empty() {
                let title = gettext(locale, "Appears on");
                album_shelf(app, ui, "appears-on", &title, &artist.appears_on);
            }

            // Related.
            if let Loadable::Loaded(related) = &page.related
                && !related.is_empty()
            {
                let artist_label = gettext(locale, "Artist");
                let title = gettext(locale, "Fans also like");
                widgets::shelf(ui, &palette, "related", &title, |ui| {
                    for artist in related {
                        let playing_here = app.playing_context_uri().as_deref()
                            == Some(artist.uri.as_str())
                            && app.believed_playing();
                        let card = widgets::card(
                            ui,
                            app,
                            pick_image(&artist.images, 640),
                            &artist.name,
                            &artist_label,
                            widgets::CardCover::portrait(playing_here),
                        );
                        if card.play {
                            if playing_here {
                                app.actions.push(Action::TogglePlay);
                            } else {
                                app.actions.push(Action::PlayContext {
                                    uri: artist.uri.clone(),
                                    offset_uri: None,
                                    offset_index: None,
                                });
                            }
                        }
                        if card.clicked {
                            app.actions
                                .push(Action::Open(Page::Artist(artist.id.clone())));
                        }
                        egui::Popup::context_menu(&card.response)
                            .id(ui.make_persistent_id(("related-artist-menu", &artist.uri)))
                            .frame(widgets::menu_frame(&palette))
                            .show(|ui| {
                                widgets::context_menu_items(
                                    ui,
                                    app,
                                    &artist.uri,
                                    &artist.name,
                                    None,
                                )
                            });
                    }
                });
            }

            // Playlists the artist is found on.
            if !artist.discovered_on.is_empty() {
                let title = gettext(locale, "Discovered on");
                playlist_shelf(app, ui, "discovered-on", &title, &artist.discovered_on);
            }
            if !artist.featuring.is_empty() {
                let title = gettext(locale, "Featuring {artist}").replace("{artist}", &artist.name);
                playlist_shelf(app, ui, "featuring", &title, &artist.featuring);
            }

            about(app, ui, id, artist);
        }
        Loadable::Loading | Loadable::NotLoaded => {
            if let Some(artist) = &preview {
                artist_hero(app, ui, artist, None);
            } else {
                ui.add_space(40.0);
            }
            if !app.network_reachable {
                widgets::empty_state(
                    ui,
                    &palette,
                    Icon::WifiOff,
                    &gettext(app.locale, "You're offline"),
                    &gettext(
                        app.locale,
                        "Spotifast will reconnect automatically when your connection returns.",
                    ),
                );
            } else {
                if let Some(artist) = &preview {
                    ui.add_enabled_ui(false, |ui| artist_actions(app, ui, artist));
                }
                widgets::loading_row(ui, &palette, app.locale);
            }
        }
        Loadable::Failed(error) => {
            let error = error.clone();
            if let Some(artist) = &preview {
                artist_hero(app, ui, artist, None);
            } else {
                ui.add_space(40.0);
            }
            if !app.network_reachable
                || error.contains("network error")
                || error.contains("Network connection error")
            {
                widgets::empty_state(
                    ui,
                    &palette,
                    Icon::WifiOff,
                    &gettext(app.locale, "You're offline"),
                    &gettext(
                        app.locale,
                        "Spotifast will reconnect automatically when your connection returns.",
                    ),
                );
            } else {
                if let Some(artist) = &preview {
                    ui.add_enabled_ui(false, |ui| artist_actions(app, ui, artist));
                }
                widgets::error_row(ui, app, &error, Some(Page::Artist(id.to_string())));
            }
        }
    }
    app.artist_pages.insert(id.to_string(), page);
}

fn artist_hero(app: &mut App, ui: &mut egui::Ui, artist: &Artist, preview: Option<&Artist>) {
    let locale = app.locale;
    let mut byline = Vec::new();
    if let Some(listeners) = artist.monthly_listeners {
        byline.push((
            ngettext(
                locale,
                // Translators: {count} is the number of people who listen to an artist in a month.
                "{count} monthly listener",
                "{count} monthly listeners",
                u32::try_from(listeners).unwrap_or(u32::MAX),
            )
            .replace("{count}", &util::format_count(listeners)),
            None,
        ));
    }
    if let Some(rank) = artist.world_rank.filter(|rank| *rank <= 500) {
        byline.push((
            // Translators: {rank} is the artist's place among all artists worldwide.
            gettext(locale, "#{rank} in the world").replace("{rank}", &rank.to_string()),
            None,
        ));
    }
    if let Some(followers) = &artist.followers {
        byline.push((
            ngettext(
                locale,
                // Translators: {count} is the number of people who follow an artist.
                "{count} follower",
                "{count} followers",
                u32::try_from(followers.total).unwrap_or(u32::MAX),
            )
            .replace("{count}", &util::format_count(followers.total)),
            None,
        ));
    }
    if !artist.genres.is_empty() {
        byline.push((
            artist
                .genres
                .iter()
                .take(3)
                .cloned()
                .collect::<Vec<_>>()
                .join(", "),
            None,
        ));
    }
    let images = hero_images(
        &artist.images,
        preview.map(|artist| artist.images.as_slice()),
        false,
    );
    hero(
        app,
        ui,
        Hero {
            images,
            liked: false,
            kind: gettext(locale, "Artist"),
            title: &artist.name,
            description: None,
            byline,
            round: true,
        },
    );
}

fn artist_actions(app: &mut App, ui: &mut egui::Ui, artist: &Artist) {
    let palette = app.palette;
    let locale = app.locale;
    let following = app.is_saved(&artist.uri).unwrap_or(false);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 18.0;
        if app.play_pending(&artist.uri) {
            theme::circle_spinner(
                ui,
                56.0,
                palette.accent,
                palette.on_accent,
                &gettext(locale, "Starting…"),
            );
        } else if theme::circle_button(
            ui,
            Icon::PlayFilled,
            56.0,
            palette.accent,
            palette.accent_hover,
            palette.on_accent,
            &gettext(locale, "Play"),
        )
        .clicked()
        {
            app.actions.push(Action::PlayContext {
                uri: artist.uri.clone(),
                offset_uri: None,
                offset_index: None,
            });
        }
        if theme::pill_button(
            ui,
            &palette,
            &if following {
                pgettext(locale, "artist", "Following")
            } else {
                pgettext(locale, "artist", "Follow")
            },
            false,
        )
        .clicked()
        {
            app.actions.push(Action::ToggleSaved(artist.uri.clone()));
        }
        let more = theme::icon_button(
            ui,
            Icon::Ellipsis,
            26.0,
            palette.secondary,
            palette.text,
            &gettext(locale, "More"),
        );
        egui::Popup::menu(&more)
            .frame(widgets::menu_frame(&palette))
            .show(|ui| widgets::context_menu_items(ui, app, &artist.uri, &artist.name, None));
    });
    ui.add_space(20.0);
}

/// The wide header image, when Spotify has one, above the artist's name.
fn banner(app: &mut App, ui: &mut egui::Ui, artist: &Artist) {
    let Some(url) = pick_image(&artist.header_images, 1280) else {
        return;
    };
    let width = ui.available_width();
    let height = (width * 0.22).clamp(90.0, 180.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    widgets::paint_cover(
        ui,
        &app.palette,
        Some(url),
        rect,
        8.0,
        Icon::User,
        Some(app.backend.art()),
    );
}

/// What the artist pinned to the top of their page.
fn pick_card(app: &mut App, ui: &mut egui::Ui, pick: &ArtistPick) {
    let palette = app.palette;
    let locale = app.locale;
    let page = Page::from_uri(&pick.uri);
    theme::section_title(ui, &palette, &gettext(locale, "Artist pick"));
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 14.0;
        let sense = if page.is_some() {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, cover) = ui.allocate_exact_size(egui::Vec2::splat(84.0), sense);
        widgets::paint_cover(
            ui,
            &palette,
            pick_image(&pick.images, 300),
            rect,
            6.0,
            Icon::Music,
            Some(app.backend.art()),
        );
        let mut open = cover.clicked();
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            if page.is_some() {
                open |= theme::link(ui, &pick.title, theme::semibold(14.5), palette.text).clicked();
            } else {
                theme::text(ui, &pick.title, theme::semibold(14.5), palette.text);
            }
            if !pick.subtitle.is_empty() {
                theme::subtle(ui, &palette, &pick.subtitle);
            }
            if let Some(comment) = pick.comment.as_deref().filter(|c| !c.is_empty()) {
                let galley = crate::bidi::layout(
                    ui.painter(),
                    comment,
                    theme::regular(13.0),
                    palette.secondary,
                    ui.available_width(),
                    3,
                    Some(crate::bidi::ELLIPSIS),
                );
                ui.add(egui::Label::new(galley).selectable(false));
            }
        });
        if open && let Some(page) = page {
            app.actions.push(Action::Open(page));
        }
    });
    ui.add_space(20.0);
}

fn album_shelf(app: &mut App, ui: &mut egui::Ui, id: &str, title: &str, albums: &[Album]) {
    let palette = app.palette;
    widgets::shelf(ui, &palette, id, title, |ui| {
        for album in albums {
            let subtitle = format!(
                "{} • {}",
                album.year().unwrap_or(""),
                app.album_kind_label(album)
            );
            let playing_here = app.playing_context_uri().as_deref() == Some(album.uri.as_str())
                && app.believed_playing();
            let card = widgets::card(
                ui,
                app,
                pick_image(&album.images, 640),
                &album.name,
                subtitle.trim_start_matches(" • "),
                widgets::CardCover::square(playing_here),
            );
            if card.play {
                if playing_here {
                    app.actions.push(Action::TogglePlay);
                } else {
                    app.actions.push(Action::PlayContext {
                        uri: album.uri.clone(),
                        offset_uri: None,
                        offset_index: None,
                    });
                }
            }
            if card.clicked {
                app.actions
                    .push(Action::Open(Page::Album(album.id.clone())));
            }
            egui::Popup::context_menu(&card.response)
                .id(ui.make_persistent_id((id, "menu", &album.uri)))
                .frame(widgets::menu_frame(&palette))
                .show(|ui| widgets::context_menu_items(ui, app, &album.uri, &album.name, None));
        }
    });
}

fn playlist_shelf(app: &mut App, ui: &mut egui::Ui, id: &str, title: &str, lists: &[Playlist]) {
    let palette = app.palette;
    let locale = app.locale;
    let kind = gettext(locale, "Playlist");
    widgets::shelf(ui, &palette, id, title, |ui| {
        for list in lists {
            let playing_here = app.playing_context_uri().as_deref() == Some(list.uri.as_str())
                && app.believed_playing();
            let card = widgets::card(
                ui,
                app,
                pick_image(&list.images, 640),
                &list.name,
                &kind,
                widgets::CardCover::square(playing_here),
            );
            if card.play {
                if playing_here {
                    app.actions.push(Action::TogglePlay);
                } else {
                    app.actions.push(Action::PlayContext {
                        uri: list.uri.clone(),
                        offset_uri: None,
                        offset_index: None,
                    });
                }
            }
            if card.clicked {
                app.actions
                    .push(Action::Open(Page::Playlist(list.id.clone())));
            }
            egui::Popup::context_menu(&card.response)
                .id(ui.make_persistent_id((id, "menu", &list.uri)))
                .frame(widgets::menu_frame(&palette))
                .show(|ui| widgets::context_menu_items(ui, app, &list.uri, &list.name, None));
        }
    });
}

/// Rows of the biography shown before "See more".
const BIOGRAPHY_ROWS: usize = 4;

fn about(app: &mut App, ui: &mut egui::Ui, id: &str, artist: &Artist) {
    let biography = artist.biography.as_deref().filter(|bio| !bio.is_empty());
    if biography.is_none() && artist.monthly_listeners.is_none() {
        return;
    }
    let palette = app.palette;
    let locale = app.locale;
    theme::section_title(ui, &palette, &gettext(locale, "About"));
    ui.add_space(8.0);
    let state_id = egui::Id::new(("artist-biography-open", id));
    let mut open = ui
        .data(|data| data.get_temp::<bool>(state_id))
        .unwrap_or(false);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 20.0;
        let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(120.0), egui::Sense::hover());
        widgets::paint_cover(
            ui,
            &palette,
            pick_image(&artist.images, 300),
            rect,
            60.0,
            Icon::User,
            Some(app.backend.art()),
        );
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            if let Some(listeners) = artist.monthly_listeners {
                let label = ngettext(
                    locale,
                    "{count} monthly listener",
                    "{count} monthly listeners",
                    u32::try_from(listeners).unwrap_or(u32::MAX),
                )
                .replace("{count}", &util::format_count(listeners));
                theme::text(ui, label, theme::semibold(14.0), palette.text);
            }
            if let Some(biography) = biography {
                let width = ui.available_width();
                let full = crate::bidi::layout(
                    ui.painter(),
                    biography,
                    theme::regular(13.5),
                    palette.secondary,
                    width,
                    usize::MAX,
                    None,
                );
                let long = full.rows.len() > BIOGRAPHY_ROWS;
                let galley = if open || !long {
                    full
                } else {
                    crate::bidi::layout(
                        ui.painter(),
                        biography,
                        theme::regular(13.5),
                        palette.secondary,
                        width,
                        BIOGRAPHY_ROWS,
                        Some(crate::bidi::ELLIPSIS),
                    )
                };
                ui.add(egui::Label::new(galley).selectable(true));
                if long {
                    ui.add_space(2.0);
                    if theme::soft_button(
                        ui,
                        &palette,
                        None,
                        &if open {
                            gettext(locale, "Show less")
                        } else {
                            gettext(locale, "See more")
                        },
                        false,
                    )
                    .clicked()
                    {
                        open = !open;
                    }
                }
            }
        });
    });
    ui.data_mut(|data| data.insert_temp(state_id, open));
    ui.add_space(20.0);
}
