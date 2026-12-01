//! Modal dialogs: playlist details, confirmations, shortcuts.

use egui::{Align, CornerRadius, Frame, Layout, Margin, Stroke};

use crate::api::models::{Album, Track};
use crate::app::App;
use crate::i18n::{Locale, gettext, ngettext};
use crate::model::{Action, Dialog, Loadable, Page};
use crate::theme::{self, Icon};
use crate::util;

pub fn show(app: &mut App, ctx: &egui::Context) {
    let Some(dialog) = app.dialog.clone() else {
        return;
    };
    let palette = app.palette;
    let locale = app.locale;
    let frame = Frame::new()
        .fill(palette.overlay)
        .stroke(Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(theme::RADIUS + 4))
        .inner_margin(Margin::same(24))
        .shadow(egui::epaint::Shadow {
            offset: [0, 10],
            blur: 40,
            spread: 0,
            color: palette.shadow,
        });
    let response = egui::Modal::new(egui::Id::new("dialog"))
        .frame(frame)
        .backdrop_color(egui::Color32::from_black_alpha(if palette.dark {
            150
        } else {
            80
        }))
        .show(ctx, |ui| {
            ui.set_width(420.0);
            match dialog {
                Dialog::PersonalAppIntro => {
                    theme::text(ui, gettext(locale, "Spotify session"), theme::bold(20.0), palette.text);
                    ui.add_space(12.0);
                    theme::text(ui, gettext(locale, "Requests use Spotify native services through your signed-in account."), theme::regular(14.0), palette.secondary);
                    ui.add_space(12.0);
                    if theme::pill_button(ui, &palette, &gettext(locale, "Close"), false).clicked() {
                        app.actions.push(Action::CloseDialog);
                    }
                }
                Dialog::CreatePlaylist { .. } => create_playlist(app, ui),
                Dialog::EditPlaylist { .. } => edit_playlist(app, ui),
                Dialog::ConfirmDeletePlaylist { id, name, owned } => {
                    theme::text(
                        ui,
                        if owned {
                            gettext(locale, "Delete playlist?")
                        } else {
                            gettext(locale, "Remove from Your Library?")
                        },
                        theme::bold(20.0),
                        palette.text,
                    );
                    ui.add_space(8.0);
                    let body = if owned {
                        // Translators: {name} is a playlist name.
                        gettext(locale, "Delete “{name}”? You can recover it from Spotify for 90 days.")
                    } else {
                        // Translators: {name} is a playlist name.
                        gettext(locale, "“{name}” will no longer appear in Your Library.")
                    }
                    .replace("{name}", &name);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(body)
                                .font(theme::regular(14.0))
                                .color(palette.secondary),
                        )
                        .wrap(),
                    );
                    ui.add_space(20.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::pill_button(
                            ui,
                            &palette,
                            &if owned {
                                gettext(locale, "Delete")
                            } else {
                                gettext(locale, "Remove")
                            },
                            true,
                        )
                        .clicked()
                        {
                            app.actions.push(Action::DeletePlaylist(id.clone()));
                        }
                        if theme::pill_button(ui, &palette, &gettext(locale, "Cancel"), false).clicked() {
                            app.actions.push(Action::CloseDialog);
                        }
                    });
                }
                Dialog::ConfirmPlaylistDuplicates {
                    playlist_id,
                    playlist_name,
                    items,
                    position,
                    duplicate_uris,
                } => {
                    let multiple = items.len() > 1;
                    theme::text(
                        ui,
                        if multiple {
                            gettext(locale, "Songs already in this playlist")
                        } else {
                            gettext(locale, "Song already in this playlist")
                        },
                        theme::bold(20.0),
                        palette.text,
                    );
                    ui.add_space(8.0);
                    let body = duplicate_message(locale, &playlist_name, &items, &duplicate_uris);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(body)
                                .font(theme::regular(14.0))
                                .color(palette.secondary),
                        )
                        .wrap(),
                    );
                    ui.add_space(20.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::pill_button(ui, &palette, &gettext(locale, "Add anyway"), true).clicked() {
                            app.actions.push(Action::ConfirmAddToPlaylist {
                                playlist_id: playlist_id.clone(),
                                playlist_name: playlist_name.clone(),
                                items: items.clone(),
                                position,
                            });
                        }
                        if theme::pill_button(ui, &palette, &gettext(locale, "Cancel"), false).clicked() {
                            app.actions.push(Action::CloseDialog);
                        }
                    });
                }
                Dialog::Shortcuts => {
                    theme::text(ui, gettext(locale, "Keyboard shortcuts"), theme::bold(20.0), palette.text);
                    ui.add_space(12.0);
                    // `theme::text` truncates, which in a grid makes each cell
                    // claim almost no width and turns "Ctrl+Shift+A" into
                    // "Ctrl…". A shortcut is unusable when abbreviated, so
                    // these cells are sized to their content.
                    let cell = |ui: &mut egui::Ui, text: &str, font: egui::FontId, color| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(text).font(font).color(color))
                                .extend()
                                .selectable(false),
                        );
                    };
                    // The list is longer than a small screen is tall, so it
                    // scrolls inside the dialog rather than running off the
                    // bottom with the Done button beyond reach.
                    let room = ui.ctx().content_rect().height() - 190.0;
                    crate::autoscroll::show(
                        ui,
                        egui::ScrollArea::vertical()
                        .max_height(room.max(120.0))
                        .auto_shrink([false, true]),
                        egui::Vec2b::new(false, true),
                        |ui| {
                            egui::Grid::new("shortcuts")
                                .num_columns(2)
                                .spacing([24.0, 8.0])
                                .show(ui, |ui| {
                                    for (keys, description) in super::keys::shortcuts(locale) {
                                        cell(ui, &keys, theme::semibold(13.0), palette.text);
                                        cell(
                                            ui,
                                            &description,
                                            theme::regular(13.5),
                                            palette.secondary,
                                        );
                                        ui.end_row();
                                    }
                                });
                        },
                    );
                    ui.add_space(16.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::pill_button(ui, &palette, &gettext(locale, "Done"), true).clicked() {
                            app.actions.push(Action::CloseDialog);
                        }
                    });
                }
                Dialog::SongInfo { track, offline_size } => {
                    song_info(app, ui, &track, offline_size.as_deref());
                }
                Dialog::PremiumNeeded => {
                    theme::text(
                        ui,
                        gettext(locale, "This account cannot play music here"),
                        theme::bold(20.0),
                        palette.text,
                    );
                    ui.add_space(8.0);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(gettext(
                                locale,
                                "Playback needs Spotify Premium. Free accounts can browse and search, but cannot play music through Spotifast.",
                            ))
                            .font(theme::regular(14.0))
                            .color(palette.secondary),
                        )
                        .wrap(),
                    );
                    ui.add_space(20.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if theme::pill_button(ui, &palette, &gettext(locale, "OK"), true).clicked() {
                            app.actions.push(Action::CloseDialog);
                        }
                    });
                }
            }
        });
    app.dialog_rect = Some(response.response.rect);
    if response.should_close() {
        app.actions.push(Action::CloseDialog);
    }
}

/// Everything `info_rows` needs, gathered from application state so the
/// row builder stays a pure function.
pub struct SongInfoInput<'a> {
    pub locale: Locale,
    pub track: &'a Track,
    /// The track's album page when it is cached: it carries the label and
    /// copyright lines that a song's own album stub lacks.
    pub album: Option<&'a Album>,
    /// `None` when the song is not downloaded; `Some(None)` while the file
    /// size is still being read.
    pub offline: Option<Option<u64>>,
    pub playing_here: bool,
    pub playing_offline: bool,
    pub bitrate_kbps: u16,
    pub normalisation: bool,
}

/// Labelled rows of the dialog. A row whose value is unknown is absent.
#[derive(Debug, Default, PartialEq)]
pub struct SongInfoRows {
    pub details: Vec<(String, String)>,
    pub technical: Vec<(String, String)>,
}

pub fn info_rows(input: &SongInfoInput) -> SongInfoRows {
    let locale = input.locale;
    let tr = |text: &'static str| gettext(locale, text).into_owned();
    let track = input.track;
    let mut details: Vec<(String, String)> = Vec::new();
    let mut push = |label: &'static str, value: String| {
        if !value.trim().is_empty() {
            details.push((gettext(locale, label).into_owned(), value));
        }
    };
    let own = track.album.as_ref();
    let date = input
        .album
        .and_then(|album| album.release_date.as_deref())
        .or_else(|| own.and_then(|album| album.release_date.as_deref()))
        .filter(|date| !date.is_empty());
    if let Some(date) = date {
        push("Released", util::format_date(locale, date));
    }
    let label = input
        .album
        .and_then(|album| album.label.as_deref())
        .or_else(|| own.and_then(|album| album.label.as_deref()))
        .filter(|label| !label.is_empty());
    if let Some(label) = label {
        push("Label", label.to_string());
    }
    let copyrights = input
        .album
        .map(|album| album.copyrights.as_slice())
        .filter(|list| !list.is_empty())
        .or_else(|| own.map(|album| album.copyrights.as_slice()))
        .unwrap_or_default();
    let mut credits: Vec<String> = Vec::new();
    for copyright in copyrights {
        let core = copyright
            .text
            .trim_start_matches(['©', '℗'])
            .trim_start_matches("(C)")
            .trim_start_matches("(P)")
            .trim();
        if core.is_empty() {
            continue;
        }
        let mark = if copyright.kind == "P" { "℗" } else { "©" };
        let line = format!("{mark} {core}");
        if !credits.contains(&line) {
            credits.push(line);
        }
    }
    if !credits.is_empty() {
        push("Rights", credits.join("\n"));
    }
    match (track.disc_number, track.track_number) {
        (Some(disc), Some(number)) if disc > 0 && number > 0 => push(
            "Position",
            tr("Disc {disc}, track {track}")
                .replace("{disc}", &disc.to_string())
                .replace("{track}", &number.to_string()),
        ),
        (_, Some(number)) if number > 0 => push(
            "Position",
            tr("Track {track}").replace("{track}", &number.to_string()),
        ),
        _ => {}
    }
    if track.duration_ms > 0 {
        push("Duration", util::format_duration_ms(track.duration_ms));
    }
    if let Some(count) = track.play_count.filter(|count| *count > 0) {
        push("Streams", util::format_count(count));
    }
    if track.explicit {
        push("Explicit", tr("Yes"));
    }
    if let Some(isrc) = track.external_ids.isrc.as_deref() {
        push("ISRC", isrc.to_string());
    }

    let mut technical: Vec<(String, String)> = Vec::new();
    match input.offline {
        Some(Some(bytes)) => technical.push((
            tr("Offline"),
            tr("Downloaded ({size} MB)")
                .replace("{size}", &format!("{:.1}", bytes as f64 / 1_048_576.0)),
        )),
        Some(None) => technical.push((tr("Offline"), tr("Downloaded"))),
        None => technical.push((tr("Offline"), tr("Not downloaded"))),
    }
    if input.playing_here {
        technical.push((
            tr("Source"),
            if input.playing_offline {
                tr("Offline download")
            } else {
                tr("Streaming")
            },
        ));
        technical.push((
            tr("Format"),
            if input.playing_offline {
                "Ogg Vorbis".to_string()
            } else {
                format!("Ogg Vorbis, {} kbps", input.bitrate_kbps)
            },
        ));
        technical.push((
            tr("Normalisation"),
            if input.normalisation {
                tr("On")
            } else {
                tr("Off")
            },
        ));
    }
    SongInfoRows { details, technical }
}

fn song_info(
    app: &mut App,
    ui: &mut egui::Ui,
    track: &Track,
    offline_size: Option<&std::sync::OnceLock<Option<u64>>>,
) {
    let palette = app.palette;
    let locale = app.locale;
    let rows = {
        let album = track
            .album
            .as_ref()
            .and_then(|album| app.album_pages.get(&album.id))
            .and_then(|page| match &page.album {
                Loadable::Loaded(album) => Some(album),
                _ => None,
            });
        let playing_here = app.current_track_uri().as_deref() == Some(track.uri.as_str())
            && matches!(app.target(), crate::app::Target::Local);
        info_rows(&SongInfoInput {
            locale,
            track,
            album,
            offline: offline_size.map(|slot| slot.get().copied().flatten()),
            playing_here,
            playing_offline: app.offline_playing,
            bitrate_kbps: app.settings.bitrate,
            normalisation: app.settings.normalisation,
        })
    };
    if offline_size.is_some_and(|slot| slot.get().is_none()) {
        ui.ctx()
            .request_repaint_after(std::time::Duration::from_millis(100));
    }
    ui.horizontal_top(|ui| {
        super::widgets::cover(ui, &palette, track.image(160), 72.0, 6.0, Icon::Music);
        ui.add_space(4.0);
        ui.vertical(|ui| {
            theme::text(ui, track.name.clone(), theme::bold(18.0), palette.text);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let count = track.artists.len();
                for (index, artist) in track.artists.iter().enumerate() {
                    let id = artist.id.clone().filter(|id| !id.is_empty());
                    if let Some(id) = id {
                        if theme::link(
                            ui,
                            artist.name.clone(),
                            theme::regular(13.5),
                            palette.secondary,
                        )
                        .clicked()
                        {
                            app.actions.push(Action::CloseDialog);
                            app.actions.push(Action::Open(Page::Artist(id)));
                        }
                    } else {
                        theme::text(
                            ui,
                            artist.name.clone(),
                            theme::regular(13.5),
                            palette.secondary,
                        );
                    }
                    if index + 1 < count {
                        theme::text(ui, ", ", theme::regular(13.5), palette.secondary);
                    }
                }
            });
            if let Some(album) = track.album.as_ref().filter(|album| !album.name.is_empty()) {
                if album.id.is_empty() {
                    theme::text(ui, album.name.clone(), theme::regular(13.0), palette.dim);
                } else if theme::link(ui, album.name.clone(), theme::regular(13.0), palette.dim)
                    .clicked()
                {
                    app.actions.push(Action::CloseDialog);
                    app.actions
                        .push(Action::Open(Page::Album(album.id.clone())));
                }
            }
        });
    });
    ui.add_space(14.0);
    let room = ui.ctx().content_rect().height() - 260.0;
    egui::ScrollArea::vertical()
        .max_height(room.max(120.0))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let value_row = |ui: &mut egui::Ui, label: &str, value: &str| {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(label)
                            .font(theme::semibold(13.0))
                            .color(palette.text),
                    )
                    .selectable(false),
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(value)
                            .font(theme::regular(13.0))
                            .color(palette.secondary),
                    )
                    .wrap(),
                );
                ui.end_row();
            };
            egui::Grid::new("song_info_details")
                .num_columns(2)
                .min_col_width(110.0)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    for (label, value) in &rows.details {
                        value_row(ui, label, value);
                    }
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(gettext(locale, "Spotify URI"))
                                .font(theme::semibold(13.0))
                                .color(palette.text),
                        )
                        .selectable(false),
                    );
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&track.uri)
                                    .font(theme::regular(12.5))
                                    .color(palette.secondary),
                            )
                            .truncate(),
                        );
                        if theme::icon_button(
                            ui,
                            Icon::Copy,
                            14.0,
                            palette.secondary,
                            palette.text,
                            &gettext(locale, "Copy"),
                        )
                        .clicked()
                        {
                            ui.ctx().copy_text(track.uri.clone());
                        }
                    });
                    ui.end_row();
                });
            ui.add_space(12.0);
            theme::text(
                ui,
                gettext(locale, "Playback"),
                theme::bold(14.0),
                palette.text,
            );
            ui.add_space(6.0);
            egui::Grid::new("song_info_technical")
                .num_columns(2)
                .min_col_width(110.0)
                .spacing([16.0, 8.0])
                .show(ui, |ui| {
                    for (label, value) in &rows.technical {
                        value_row(ui, label, value);
                    }
                });
        });
    ui.add_space(16.0);
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if theme::pill_button(ui, &palette, &gettext(locale, "Done"), true).clicked() {
            app.actions.push(Action::CloseDialog);
        }
    });
}

fn duplicate_message(
    locale: Locale,
    playlist_name: &str,
    items: &[crate::api::models::PlayableItem],
    duplicate_uris: &[String],
) -> String {
    let mut seen = std::collections::HashSet::new();
    let names: Vec<&str> = items
        .iter()
        .filter(|item| duplicate_uris.iter().any(|uri| uri == item.uri()))
        .map(crate::api::models::PlayableItem::name)
        .filter(|name| seen.insert(*name))
        .collect();
    let one_item = items.len() == 1;
    let message = match names.as_slice() {
        [] if one_item => {
            // Translators: {playlist} is a playlist name.
            gettext(
                locale,
                "This song is already in “{playlist}”. Add it again?",
            )
        }
        [] => {
            // Translators: {playlist} is a playlist name.
            gettext(
                locale,
                "This song is already in “{playlist}”. Add them anyway?",
            )
        }
        [name] if one_item => {
            // Translators: {name} is a song name and {playlist} a playlist name.
            gettext(locale, "“{name}” is already in “{playlist}”. Add it again?")
                .replace("{name}", name)
                .into()
        }
        [name] => {
            // Translators: {name} is a song name and {playlist} a playlist name.
            gettext(
                locale,
                "“{name}” is already in “{playlist}”. Add them anyway?",
            )
            .replace("{name}", name)
            .into()
        }
        [first, second] => {
            // Translators: {first} and {second} are song names, {playlist} a playlist name.
            gettext(
                locale,
                "“{first}” and “{second}” are already in “{playlist}”. Add them anyway?",
            )
            .replace("{first}", first)
            .replace("{second}", second)
            .into()
        }
        [first, second, rest @ ..] => ngettext(
            locale,
            // Translators: {first} and {second} are song names, {count} is how many more songs are already in the playlist, and {playlist} is a playlist name.
            "“{first}”, “{second}”, and {count} more are already in “{playlist}”. Add them anyway?",
            "“{first}”, “{second}”, and {count} more are already in “{playlist}”. Add them anyway?",
            rest.len() as u32,
        )
        .replace("{first}", first)
        .replace("{second}", second)
        .replace("{count}", &rest.len().to_string())
        .into(),
    };
    message.replace("{playlist}", playlist_name)
}

fn text_field(
    ui: &mut egui::Ui,
    palette: &theme::Palette,
    locale: crate::i18n::Locale,
    id: &str,
    text: &mut String,
    hint: &str,
    focus: bool,
) -> egui::Response {
    let response = Frame::new()
        .fill(palette.surface)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            super::widgets::text_edit(
                ui,
                locale,
                egui::TextEdit::singleline(text)
                    .id(egui::Id::new(id))
                    .hint_text(egui::RichText::new(hint).color(palette.dim))
                    .font(theme::regular(14.0))
                    .frame(egui::Frame::NONE)
                    .desired_width(f32::INFINITY),
            )
        })
        .inner;
    if focus && ui.memory(|memory| memory.focused().is_none()) {
        response.request_focus();
    }
    response
}

fn create_playlist(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let locale = app.locale;
    let busy = app.playlist_busy;
    let Some(Dialog::CreatePlaylist {
        name,
        public,
        add_uris,
    }) = &mut app.dialog
    else {
        return;
    };
    theme::text(
        ui,
        gettext(locale, "New playlist"),
        theme::bold(20.0),
        palette.text,
    );
    ui.add_space(12.0);
    theme::text(
        ui,
        gettext(locale, "Name"),
        theme::medium(13.0),
        palette.secondary,
    );
    let field = text_field(
        ui,
        &palette,
        locale,
        "playlist-name",
        name,
        &gettext(locale, "My playlist"),
        true,
    );
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        super::widgets::switch(ui, &palette, &gettext(locale, "Public playlist"), public);
        theme::text(
            ui,
            gettext(locale, "Public playlist"),
            theme::regular(14.0),
            palette.text,
        );
    });
    if !add_uris.is_empty() {
        ui.add_space(6.0);
        let count = add_uris.len();
        theme::text(
            ui,
            ngettext(
                locale,
                // Translators: {count} is the number of songs.
                "{count} song will be added.",
                "{count} songs will be added.",
                count as u32,
            )
            .replace("{count}", &count.to_string()),
            theme::regular(13.0),
            palette.secondary,
        );
    }
    ui.add_space(20.0);
    let submit = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
    let name_value = name.trim().to_string();
    let public_value = *public;
    let uris = add_uris.clone();
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if busy {
            theme::spinner(ui, 18.0, palette.accent);
        } else {
            let create = theme::pill_button(ui, &palette, &gettext(locale, "Create"), true)
                .clicked()
                || submit;
            if create && !name_value.is_empty() {
                app.actions.push(Action::CreatePlaylist {
                    name: name_value.clone(),
                    public: public_value,
                    add_uris: uris.clone(),
                });
            }
            if theme::pill_button(ui, &palette, &gettext(locale, "Cancel"), false).clicked() {
                app.actions.push(Action::CloseDialog);
            }
        }
    });
}

fn edit_playlist(app: &mut App, ui: &mut egui::Ui) {
    let existing_image = if let Some(Dialog::EditPlaylist { id, .. }) = &app.dialog {
        app.library
            .playlists
            .get()
            .and_then(|playlists| playlists.iter().find(|playlist| &playlist.id == id))
            .and_then(|playlist| crate::api::models::pick_image(&playlist.images, 100))
            .map(str::to_owned)
    } else {
        None
    };
    let palette = app.palette;
    let locale = app.locale;
    let busy = app.playlist_busy;
    let Some(Dialog::EditPlaylist {
        cover,
        id,
        name,
        description,
        public,
    }) = &mut app.dialog
    else {
        return;
    };
    theme::text(
        ui,
        gettext(locale, "Edit details"),
        theme::bold(20.0),
        palette.text,
    );
    ui.add_space(12.0);
    egui::ScrollArea::vertical()
        .max_height((ui.ctx().content_rect().height() - 210.0).max(100.0))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if let Some(selected) = &cover.selection {
                    crate::images::mark_visible(ui.ctx(), &selected.uri);
                    ui.ctx()
                        .include_bytes(selected.uri.clone(), selected.jpeg.clone());
                    ui.add(
                        egui::Image::new(selected.uri.clone())
                            .fit_to_exact_size(egui::vec2(72.0, 72.0))
                            .alt_text(gettext(locale, "Selected playlist cover")),
                    );
                } else if let Some(url) = &existing_image {
                    crate::images::mark_visible(ui.ctx(), url);
                    ui.add(
                        egui::Image::new(url)
                            .fit_to_exact_size(egui::vec2(72.0, 72.0))
                            .alt_text(gettext(locale, "Current playlist cover")),
                    );
                }
                ui.vertical(|ui| {
                    if cover.request.is_some() || cover.uploading.is_some() {
                        theme::spinner(ui, 18.0, palette.accent);
                        theme::text(
                            ui,
                            if cover.uploading.is_some() {
                                gettext(locale, "Uploading cover…")
                            } else {
                                gettext(locale, "Choosing cover…")
                            },
                            theme::regular(13.0),
                            palette.secondary,
                        );
                    } else {
                        if theme::pill_button(ui, &palette, &gettext(locale, "Change cover"), false)
                            .clicked()
                        {
                            app.actions.push(Action::ChoosePlaylistCover(id.clone()));
                        }
                        if cover.selection.is_some()
                            && theme::pill_button(
                                ui,
                                &palette,
                                &gettext(locale, "Upload cover"),
                                true,
                            )
                            .clicked()
                        {
                            app.actions.push(Action::UploadPlaylistCover(id.clone()));
                        }
                    }
                });
            });
            if let Some(error) = &cover.error {
                ui.add(egui::Label::new(egui::RichText::new(error).color(palette.text)).wrap());
            }
            ui.add_space(10.0);
            theme::text(
                ui,
                gettext(locale, "Name"),
                theme::medium(13.0),
                palette.secondary,
            );
            text_field(
                ui,
                &palette,
                locale,
                "edit-name",
                name,
                &gettext(locale, "Playlist name"),
                true,
            );
            ui.add_space(10.0);
            theme::text(
                ui,
                gettext(locale, "Description"),
                theme::medium(13.0),
                palette.secondary,
            );
            Frame::new()
                .fill(palette.surface)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    super::widgets::text_edit(
                        ui,
                        locale,
                        egui::TextEdit::multiline(description)
                            .id(egui::Id::new("edit-description"))
                            .hint_text(
                                egui::RichText::new(gettext(locale, "Optional description"))
                                    .color(palette.dim),
                            )
                            .font(theme::regular(14.0))
                            .frame(egui::Frame::NONE)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY),
                    );
                });
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                // Unknown shows as off; only a change of the switch is sent, so
                // a playlist nothing has described keeps whatever it was.
                let mut shown = public.unwrap_or(false);
                if super::widgets::switch(
                    ui,
                    &palette,
                    &gettext(locale, "Public playlist"),
                    &mut shown,
                )
                .changed()
                {
                    *public = Some(shown);
                }
                theme::text(
                    ui,
                    gettext(locale, "Public playlist"),
                    theme::regular(14.0),
                    palette.text,
                );
            });
        });
    ui.add_space(20.0);
    let id = id.clone();
    let busy = busy || cover.uploading.is_some() || cover.request.is_some();
    let name_value = name.trim().to_string();
    let description_value = description.trim().to_string();
    let public_value = *public;
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if busy {
            theme::spinner(ui, 18.0, palette.accent);
        } else {
            if theme::pill_button(ui, &palette, &gettext(locale, "Save"), true).clicked()
                && !name_value.is_empty()
            {
                app.actions.push(Action::UpdatePlaylist {
                    id: id.clone(),
                    name: name_value.clone(),
                    description: description_value.clone(),
                    public: public_value,
                });
            }
            if theme::pill_button(ui, &palette, &gettext(locale, "Cancel"), false).clicked() {
                app.actions.push(Action::CloseDialog);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::duplicate_message;
    use crate::api::models::{PlayableItem, Track};
    use crate::i18n::Locale;

    fn song(uri: &str, name: &str) -> PlayableItem {
        PlayableItem::Track(Track {
            uri: uri.into(),
            name: name.into(),
            ..Default::default()
        })
    }

    fn input(track: &Track, locale: Locale) -> super::SongInfoInput<'_> {
        super::SongInfoInput {
            locale,
            track,
            album: None,
            offline: None,
            playing_here: false,
            playing_offline: false,
            bitrate_kbps: 320,
            normalisation: false,
        }
    }

    #[test]
    fn info_rows_hide_unknown_fields() {
        let track = Track {
            uri: "spotify:track:honey".into(),
            name: "Honey".into(),
            ..Default::default()
        };
        let rows = super::info_rows(&input(&track, Locale::English));
        assert!(rows.details.is_empty());
        assert_eq!(rows.technical.len(), 1);
        assert_eq!(rows.technical[0].1, "Not downloaded");
    }

    #[test]
    fn info_rows_show_known_fields_and_prefer_the_album_page() {
        let mut track = Track {
            uri: "spotify:track:honey".into(),
            name: "Honey".into(),
            duration_ms: 215_000,
            explicit: true,
            disc_number: Some(1),
            track_number: Some(5),
            play_count: Some(1_234_567),
            ..Default::default()
        };
        track.external_ids.isrc = Some("USABC1234567".into());
        let album = crate::api::models::Album {
            label: Some("Big Label".into()),
            release_date: Some("2024-01-05".into()),
            copyrights: vec![crate::api::models::Copyright {
                text: "2024 Big Label".into(),
                kind: "P".into(),
            }],
            ..Default::default()
        };
        let mut wanted = input(&track, Locale::English);
        wanted.album = Some(&album);
        wanted.offline = Some(Some(3 * 1_048_576));
        wanted.playing_here = true;
        let rows = super::info_rows(&wanted);
        let find = |label: &str| {
            rows.details
                .iter()
                .chain(rows.technical.iter())
                .find(|(name, _)| name == label)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(find("Label"), Some("Big Label"));
        assert_eq!(find("Rights"), Some("\u{2117} 2024 Big Label"));
        assert_eq!(find("Position"), Some("Disc 1, track 5"));
        assert_eq!(find("Duration"), Some("3:35"));
        assert_eq!(find("Streams"), Some("1,234,567"));
        assert_eq!(find("Explicit"), Some("Yes"));
        assert_eq!(find("ISRC"), Some("USABC1234567"));
        assert_eq!(find("Offline"), Some("Downloaded (3.0 MB)"));
        assert_eq!(find("Format"), Some("Ogg Vorbis, 320 kbps"));
        assert_eq!(find("Normalisation"), Some("Off"));
    }

    #[test]
    fn duplicate_dialog_names_the_song() {
        let items = vec![song("spotify:track:honey", "Honey")];
        let message = duplicate_message(
            Locale::English,
            "The best music ever",
            &items,
            &["spotify:track:honey".into()],
        );

        assert_eq!(
            message,
            "“Honey” is already in “The best music ever”. Add it again?"
        );
    }

    #[test]
    fn duplicate_dialog_names_only_the_duplicates_in_a_selection() {
        let items = vec![
            song("spotify:track:honey", "Honey"),
            song("spotify:track:new", "New song"),
        ];
        let message = duplicate_message(
            Locale::English,
            "The best music ever",
            &items,
            &["spotify:track:honey".into()],
        );

        assert_eq!(
            message,
            "“Honey” is already in “The best music ever”. Add them anyway?"
        );
    }
}
