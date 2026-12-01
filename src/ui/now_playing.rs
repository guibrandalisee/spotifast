//! The Now playing view: the playing song's cover, its artist and what comes
//! next, in the right column it shares with the lyrics.

use egui::{Align, CornerRadius, Frame, Layout, Margin, Sense, Stroke, vec2};

use crate::api::models::{Artist, Concert, pick_image};
use crate::app::App;
use crate::i18n::{gettext, ngettext, pgettext};
use crate::model::{Action, Page};
use crate::theme::{self, Icon};
use crate::util;

use super::widgets;

/// The most upcoming concerts the view lists.
const MAX_CONCERTS: usize = 3;
/// The biography is cut after this many rows.
const BIOGRAPHY_ROWS: usize = 4;
/// Room kept under the content so the last card scrolls clear of the queue
/// dock, which is 116 points tall when closed.
const DOCK_CLEARANCE: f32 = 124.0;
const CARD_RADIUS: u8 = 10;

/// What the artist card shows, copied out so drawing can push actions.
struct ArtistCard {
    name: String,
    uri: String,
    id: String,
    monthly_listeners: Option<u64>,
    biography: Option<String>,
    image: Option<String>,
    concerts: Vec<Concert>,
    loading: bool,
}

/// The header and scrolling contents, alone in the panel or as the upper
/// half of the panel they share with the queue. `window_top` clears the
/// window controls.
pub(super) fn panel_body(app: &mut App, ui: &mut egui::Ui, window_top: f32) {
    let palette = app.palette;
    ui.add_space(window_top);
    header(app, ui);
    ui.add_space(8.0);
    let Some(now) = app.now_playing() else {
        widgets::empty_state(
            ui,
            &palette,
            Icon::Disc,
            &gettext(app.locale, "Nothing playing"),
            &gettext(app.locale, "Play a song to see it here."),
        );
        return;
    };
    let artist_id = (!now.is_episode)
        .then(|| now.artists.first().and_then(|artist| artist.id.clone()))
        .flatten();
    if let Some(id) = &artist_id {
        request_artist(app, ui.ctx(), id);
    }
    let card = artist_id.as_deref().map(|id| artist_card(app, &now, id));
    egui::ScrollArea::vertical()
        .id_salt("now-playing-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            song(app, ui, &now);
            if let Some(card) = &card {
                ui.add_space(16.0);
                about_the_artist(app, ui, card);
                if !card.concerts.is_empty() {
                    ui.add_space(12.0);
                    on_tour(app, ui, &card.concerts);
                }
            }
            // With the queue docked below, its first row is already there.
            if !app.show_queue_panel {
                next_in_queue(app, ui);
            }
            if app.show_queue_panel {
                ui.add_space(DOCK_CLEARANCE);
            }
        });
}

/// "Playing from" with the context's name, and the close button.
fn header(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    let from = app.playing_from();
    let mut open = None;
    let mut close = false;
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.add_space(4.0);
            match &from {
                Some(from) => {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        theme::text(
                            ui,
                            gettext(app.locale, "Playing from"),
                            theme::regular(12.0),
                            palette.secondary,
                        );
                        match &from.page {
                            Some(page) => {
                                if theme::link(ui, &from.name, theme::bold(16.0), palette.text)
                                    .clicked()
                                {
                                    open = Some(page.clone());
                                }
                            }
                            None => {
                                theme::text(ui, &from.name, theme::bold(16.0), palette.text);
                            }
                        }
                    });
                }
                None => {
                    theme::text(
                        ui,
                        gettext(app.locale, "Now playing"),
                        theme::bold(18.0),
                        palette.text,
                    );
                }
            }
        },
        |ui| {
            close = theme::icon_button(
                ui,
                Icon::X,
                18.0,
                palette.secondary,
                palette.text,
                &gettext(app.locale, "Close"),
            )
            .clicked();
        },
    );
    if let Some(page) = open {
        app.actions.push(Action::Open(page));
    }
    if close {
        app.actions.push(Action::ToggleNowPlayingPanel);
    }
}

/// Starts loading the artist once per change of the playing artist; the
/// artist page's own loading serves the result.
fn request_artist(app: &mut App, ctx: &egui::Context, id: &str) {
    let asked = egui::Id::new("now-playing-artist-asked");
    let needs = match app.artist_pages.get(id) {
        // Connected, so the load inserts the page and the next frame lands
        // in the arms below. Offline there is nothing to ask.
        None => app.is_connected(),
        Some(page) if page.artist.needs_load() => {
            // A failed load is asked again only for another artist, not
            // every frame.
            ctx.data(|data| data.get_temp::<String>(asked)).as_deref() != Some(id)
        }
        Some(_) => false,
    };
    if needs {
        ctx.data_mut(|data| data.insert_temp(asked, id.to_string()));
        app.ensure_loaded(Page::Artist(id.to_string()));
    }
}

fn artist_card(app: &App, now: &crate::app::NowPlaying, id: &str) -> ArtistCard {
    let page = app.artist_pages.get(id);
    match page.and_then(|page| page.artist.get()) {
        Some(artist) => from_artist(artist, id),
        None => ArtistCard {
            name: now
                .artists
                .first()
                .map(|artist| artist.name.clone())
                .unwrap_or_default(),
            uri: format!("spotify:artist:{id}"),
            id: id.to_string(),
            monthly_listeners: None,
            biography: None,
            image: None,
            concerts: Vec::new(),
            loading: page
                .is_none_or(|page| !matches!(page.artist, crate::model::Loadable::Failed(_))),
        },
    }
}

fn from_artist(artist: &Artist, id: &str) -> ArtistCard {
    ArtistCard {
        name: artist.name.clone(),
        uri: if artist.uri.is_empty() {
            format!("spotify:artist:{id}")
        } else {
            artist.uri.clone()
        },
        id: id.to_string(),
        monthly_listeners: artist.monthly_listeners,
        biography: artist
            .biography
            .as_ref()
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty()),
        image: pick_image(&artist.header_images, 640)
            .or_else(|| pick_image(&artist.images, 640))
            .map(str::to_string),
        concerts: artist.concerts.iter().take(MAX_CONCERTS).cloned().collect(),
        loading: false,
    }
}

fn card_frame(palette: &theme::Palette) -> Frame {
    Frame::new()
        .fill(palette.surface)
        .stroke(Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::same(12))
}

/// The large cover, the title and artists, and the like button.
fn song(app: &mut App, ui: &mut egui::Ui, now: &crate::app::NowPlaying) {
    let palette = app.palette;
    let size = ui.available_width().min(520.0);
    let (rect, _) = ui.allocate_exact_size(vec2(size, size), Sense::hover());
    widgets::paint_cover(
        ui,
        &palette,
        now.art_url.as_deref().or(now.art_small.as_deref()),
        rect,
        8.0,
        Icon::Music,
        None,
    );
    ui.add_space(14.0);
    let saved = app.is_saved(&now.uri).unwrap_or(false);
    let mut open = None;
    let mut like = false;
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let target = if now.is_episode {
                    now.show_id.clone().map(Page::Show)
                } else {
                    now.album_id.clone().map(Page::Album)
                };
                match target {
                    Some(page) => {
                        if theme::link(ui, &now.title, theme::bold(22.0), palette.text).clicked() {
                            open = Some(page);
                        }
                    }
                    None => {
                        theme::text(ui, &now.title, theme::bold(22.0), palette.text);
                    }
                }
                if now.is_episode || now.artists.is_empty() {
                    theme::text(ui, &now.subtitle, theme::regular(14.0), palette.secondary);
                    return;
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    for (index, artist) in now.artists.iter().enumerate() {
                        if index > 0 {
                            theme::text(ui, ", ", theme::regular(14.0), palette.secondary);
                        }
                        match &artist.id {
                            Some(id) => {
                                if theme::link(
                                    ui,
                                    &artist.name,
                                    theme::regular(14.0),
                                    palette.secondary,
                                )
                                .clicked()
                                {
                                    open = Some(Page::Artist(id.clone()));
                                }
                            }
                            None => {
                                theme::text(
                                    ui,
                                    &artist.name,
                                    theme::regular(14.0),
                                    palette.secondary,
                                );
                            }
                        }
                    }
                });
            });
        },
        |ui| {
            if now.is_episode {
                return;
            }
            let (icon, color, tooltip) = if saved {
                (
                    Icon::HeartFilled,
                    palette.accent,
                    gettext(app.locale, "Remove from Liked Songs"),
                )
            } else {
                (
                    Icon::Heart,
                    palette.secondary,
                    gettext(app.locale, "Save to Liked Songs"),
                )
            };
            like = theme::icon_button(ui, icon, 22.0, color, palette.text, &tooltip).clicked();
        },
    );
    if let Some(page) = open {
        app.actions.push(Action::Open(page));
    }
    if like {
        app.actions.push(Action::ToggleSaved(now.uri.clone()));
    }
}

fn about_the_artist(app: &mut App, ui: &mut egui::Ui, card: &ArtistCard) {
    let palette = app.palette;
    let locale = app.locale;
    let following = app.is_saved(&card.uri).unwrap_or(false);
    let mut open = false;
    let mut follow = false;
    card_frame(&palette).show(ui, |ui| {
        ui.set_width(ui.available_width());
        theme::text(
            ui,
            gettext(locale, "About the artist"),
            theme::bold(15.0),
            palette.text,
        );
        ui.add_space(8.0);
        if let Some(image) = &card.image {
            let (rect, response) =
                ui.allocate_exact_size(vec2(ui.available_width(), 150.0), Sense::click());
            widgets::paint_cover(ui, &palette, Some(image), rect, 8.0, Icon::Music, None);
            open |= response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked();
            ui.add_space(8.0);
        }
        egui::Sides::new().shrink_left().show(
            ui,
            |ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    open |= theme::link(ui, &card.name, theme::bold(16.0), palette.text).clicked();
                    if let Some(listeners) = card.monthly_listeners {
                        let text = ngettext(
                            locale,
                            // Translators: {count} is how many people listen to an artist in a month.
                            "{count} monthly listener",
                            "{count} monthly listeners",
                            u32::try_from(listeners).unwrap_or(u32::MAX),
                        )
                        .replace("{count}", &util::format_count(listeners));
                        theme::text(ui, text, theme::regular(13.0), palette.secondary);
                    }
                });
            },
            |ui| {
                follow = theme::pill_button(
                    ui,
                    &palette,
                    &if following {
                        pgettext(locale, "artist", "Following")
                    } else {
                        pgettext(locale, "artist", "Follow")
                    },
                    false,
                )
                .clicked();
            },
        );
        if let Some(biography) = &card.biography {
            ui.add_space(8.0);
            let galley = crate::bidi::layout(
                ui.painter(),
                biography,
                theme::regular(13.0),
                palette.secondary,
                ui.available_width(),
                BIOGRAPHY_ROWS,
                Some(crate::bidi::ELLIPSIS),
            );
            let response = ui.add(
                egui::Label::new(galley)
                    .selectable(false)
                    .sense(Sense::click()),
            );
            open |= response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked();
        } else if card.loading {
            ui.add_space(8.0);
            widgets::loading_row(ui, &palette, locale);
        }
    });
    if open {
        app.actions
            .push(Action::Open(Page::Artist(card.id.clone())));
    }
    if follow {
        app.actions.push(Action::ToggleSaved(card.uri.clone()));
    }
}

fn on_tour(app: &App, ui: &mut egui::Ui, concerts: &[Concert]) {
    let palette = app.palette;
    card_frame(&palette).show(ui, |ui| {
        ui.set_width(ui.available_width());
        theme::text(
            ui,
            gettext(app.locale, "On tour"),
            theme::bold(15.0),
            palette.text,
        );
        for concert in concerts {
            ui.add_space(8.0);
            if let Some(date) = &concert.date {
                theme::text(
                    ui,
                    util::format_date(app.locale, date),
                    theme::semibold(12.0),
                    palette.accent,
                );
            }
            if !concert.title.is_empty() {
                theme::text(ui, &concert.title, theme::medium(13.5), palette.text);
            }
            let place = [concert.venue.as_deref(), concert.city.as_deref()]
                .into_iter()
                .flatten()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            if !place.is_empty() {
                theme::text(ui, place, theme::regular(12.0), palette.secondary);
            }
        }
    });
}

/// The song that plays after this one, with a way to the whole queue.
fn next_in_queue(app: &mut App, ui: &mut egui::Ui) {
    let palette = app.palette;
    if app.queue.get().is_none_or(|queue| queue.queue.is_empty()) {
        return;
    }
    ui.add_space(16.0);
    let mut open_queue = false;
    egui::Sides::new().shrink_left().show(
        ui,
        |ui| {
            theme::text(
                ui,
                gettext(app.locale, "Next in queue"),
                theme::bold(15.0),
                palette.text,
            );
        },
        |ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                open_queue = theme::link(
                    ui,
                    gettext(app.locale, "Open queue"),
                    theme::semibold(12.0),
                    palette.secondary,
                )
                .clicked();
            });
        },
    );
    ui.add_space(4.0);
    super::queue::queue_row(app, ui, 0, true, 0.0);
    if open_queue {
        app.actions.push(Action::ToggleQueuePanel);
    }
}
