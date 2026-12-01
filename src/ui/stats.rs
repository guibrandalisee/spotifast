//! Your stats: what you listened to, from the plays made in this app.
//!
//! Everything here comes from the local tallies in [`crate::stats`]; nothing
//! is asked of Spotify. A summary is built once per period, tally revision and
//! day, and kept until one of them changes.

use std::sync::Arc;

use egui::{CornerRadius, Frame, Margin, Rect, Sense, Stroke, Ui, pos2, vec2};

use crate::api::models::PlayableItem;
use crate::app::App;
use crate::i18n::{gettext, ngettext};
use crate::model::{Action, Page, RowContext};
use crate::stats::{Period, Summary};
use crate::theme::{self, Palette};

use super::widgets::{self, TrackRow};

/// A summary with the rows already built, so a repaint does no work.
struct View {
    summary: Summary,
    items: Vec<PlayableItem>,
    uris: Arc<[String]>,
}

type CacheKey = (Period, u64, jiff::civil::Date);

fn view(app: &App, ui: &Ui, period: Period) -> Arc<View> {
    let today = jiff::Zoned::now().date();
    let key: CacheKey = (period, app.plays.stats().revision(), today);
    let id = egui::Id::new("stats-view");
    if let Some((held, view)) = ui
        .ctx()
        .data(|data| data.get_temp::<(CacheKey, Arc<View>)>(id))
        && held == key
    {
        return view;
    }
    let summary = app.plays.stats().summary(period, today);
    let items: Vec<PlayableItem> = summary
        .top_tracks
        .iter()
        .map(|ranked| PlayableItem::Track(ranked.track.clone()))
        .collect();
    let uris: Arc<[String]> = summary
        .top_tracks
        .iter()
        .map(|ranked| ranked.track.uri.clone())
        .collect::<Vec<_>>()
        .into();
    let view = Arc::new(View {
        summary,
        items,
        uris,
    });
    ui.ctx()
        .data_mut(|data| data.insert_temp(id, (key, Arc::clone(&view))));
    view
}

pub fn show(app: &mut App, ui: &mut Ui) {
    let palette = app.palette;
    let locale = app.locale;
    ui.add_space(12.0);
    theme::text(
        ui,
        gettext(locale, "Your stats"),
        theme::bold(30.0),
        palette.text,
    );
    ui.add_space(4.0);
    theme::text(
        ui,
        gettext(
            locale,
            "Built from what you play in Spotifast. It stays on this computer.",
        ),
        theme::regular(13.5),
        palette.secondary,
    );
    ui.add_space(18.0);

    let period_id = egui::Id::new("stats-period");
    let mut period = ui
        .ctx()
        .data(|data| data.get_temp::<Period>(period_id))
        .unwrap_or(Period::Month);
    let options = [
        (Period::Week, gettext(locale, "Last 7 days")),
        (Period::Month, gettext(locale, "Last 4 weeks")),
        (Period::Year, gettext(locale, "Last 12 months")),
        (Period::All, gettext(locale, "All time")),
    ];
    let labelled: Vec<(Period, &str)> = options
        .iter()
        .map(|(period, label)| (*period, label.as_ref()))
        .collect();
    if let Some(chosen) = widgets::chips(ui, &palette, &labelled, period) {
        period = chosen;
        ui.ctx()
            .data_mut(|data| data.insert_temp(period_id, period));
    }
    ui.add_space(18.0);

    let view = view(app, ui, period);
    let summary = &view.summary;
    if summary.plays == 0 {
        theme::text(
            ui,
            gettext(locale, "Nothing to show yet"),
            theme::bold(17.0),
            palette.text,
        );
        ui.add_space(4.0);
        theme::text(
            ui,
            gettext(
                locale,
                "A song counts after you have listened to it for 30 seconds, or halfway through a shorter one. Play some music and your numbers will appear here.",
            ),
            theme::regular(13.5),
            palette.secondary,
        );
        return;
    }

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(12.0, 12.0);
        tile(
            ui,
            &palette,
            &summary.minutes.to_string(),
            &gettext(locale, "Minutes listened"),
        );
        tile(
            ui,
            &palette,
            &summary.plays.to_string(),
            &gettext(locale, "Plays"),
        );
        tile(
            ui,
            &palette,
            &summary.songs.to_string(),
            &gettext(locale, "Different songs"),
        );
        tile(
            ui,
            &palette,
            &summary.artists.to_string(),
            &gettext(locale, "Different artists"),
        );
    });
    ui.add_space(24.0);

    theme::section_title(ui, &palette, &gettext(locale, "Top songs"));
    ui.add_space(4.0);
    let context = RowContext::Uris(Arc::clone(&view.uris));
    let compact = app.settings.tracklist_compact;
    for (index, (item, ranked)) in view.items.iter().zip(&summary.top_tracks).enumerate() {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.allocate_ui_with_layout(
                vec2(84.0, 40.0),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    theme::text(
                        ui,
                        plays_label(locale, ranked.tally.plays),
                        theme::medium(13.0),
                        palette.secondary,
                    );
                },
            );
            ui.vertical(|ui| {
                widgets::track_row(
                    ui,
                    app,
                    TrackRow {
                        index,
                        number: None,
                        item,
                        context: &context,
                        show_cover: !compact,
                        show_album: true,
                        show_play_count: false,
                        show_release_date: false,
                        added_at: None,
                        added_by: None,
                        show_added_by: false,
                        compact: false,
                        thin: compact,
                        shift: 0.0,
                        picked: false,
                        picked_songs: &[],
                    },
                );
            });
        });
    }
    ui.add_space(24.0);

    theme::section_title(ui, &palette, &gettext(locale, "Top artists"));
    ui.add_space(8.0);
    for (index, ranked) in summary.top_artists.iter().enumerate() {
        let name = if ranked.artist.name.is_empty() {
            gettext(locale, "Unknown artist").into_owned()
        } else {
            ranked.artist.name.clone()
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            theme::text(
                ui,
                format!("{}", index + 1),
                theme::medium(13.0),
                palette.secondary,
            );
            let clicked = match &ranked.artist.id {
                Some(_) => theme::link(ui, name, theme::semibold(15.0), palette.text).clicked(),
                None => {
                    theme::text(ui, name, theme::semibold(15.0), palette.text);
                    false
                }
            };
            theme::text(
                ui,
                plays_label(locale, ranked.tally.plays),
                theme::regular(13.0),
                palette.secondary,
            );
            if clicked && let Some(id) = &ranked.artist.id {
                app.actions.push(Action::Open(Page::Artist(id.clone())));
            }
        });
        ui.add_space(6.0);
    }
    ui.add_space(18.0);

    theme::section_title(ui, &palette, &gettext(locale, "Time of day"));
    ui.add_space(8.0);
    let hours: Vec<String> = (0..24)
        .map(|hour| {
            if hour % 3 == 0 {
                hour.to_string()
            } else {
                String::new()
            }
        })
        .collect();
    bars(ui, &palette, &summary.by_hour, &hours);
    ui.add_space(24.0);

    theme::section_title(ui, &palette, &gettext(locale, "Day of the week"));
    ui.add_space(8.0);
    let weekdays = [
        gettext(locale, "Mon"),
        gettext(locale, "Tue"),
        gettext(locale, "Wed"),
        gettext(locale, "Thu"),
        gettext(locale, "Fri"),
        gettext(locale, "Sat"),
        gettext(locale, "Sun"),
    ]
    .map(|label| label.into_owned());
    bars(ui, &palette, &summary.by_weekday, &weekdays);
}

fn plays_label(locale: crate::i18n::Locale, plays: u32) -> String {
    ngettext(
        locale,
        // Translators: Keep {count} exactly as written. It becomes a number of plays.
        "{count} play",
        "{count} plays",
        plays,
    )
    .replace("{count}", &plays.to_string())
}

/// A number with a caption under it, on a soft card.
fn tile(ui: &mut Ui, palette: &Palette, value: &str, caption: &str) {
    Frame::new()
        .fill(palette.surface)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(18, 14))
        .show(ui, |ui| {
            ui.set_min_width(120.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                theme::text(ui, value, theme::bold(26.0), palette.text);
                theme::text(ui, caption, theme::regular(12.5), palette.secondary);
            });
        });
}

/// A row of bars, tallest filling the height, with a label under each.
fn bars(ui: &mut Ui, palette: &Palette, values: &[u32], labels: &[String]) {
    const HEIGHT: f32 = 110.0;
    const LABEL: f32 = 18.0;
    let width = ui.available_width().min(720.0);
    let (rect, response) = ui.allocate_exact_size(vec2(width, HEIGHT + LABEL), Sense::hover());
    if !ui.is_rect_visible(rect) || values.is_empty() {
        return;
    }
    let max = values.iter().copied().max().unwrap_or(0).max(1);
    let slot = rect.width() / values.len() as f32;
    let bar_width = (slot * 0.7).max(2.0);
    let painter = ui.painter();
    let baseline = rect.top() + HEIGHT;
    painter.hline(rect.x_range(), baseline, Stroke::new(1.0, palette.outline));
    let hovered = response.hover_pos();
    for (index, value) in values.iter().enumerate() {
        let center = rect.left() + slot * (index as f32 + 0.5);
        let tall = HEIGHT * (*value as f32 / max as f32);
        let bar = Rect::from_min_max(
            pos2(
                center - bar_width / 2.0,
                baseline - tall.max(if *value > 0 { 2.0 } else { 0.0 }),
            ),
            pos2(center + bar_width / 2.0, baseline),
        );
        let slot_rect = Rect::from_min_max(
            pos2(center - slot / 2.0, rect.top()),
            pos2(center + slot / 2.0, rect.bottom()),
        );
        let color = if *value == max {
            palette.accent
        } else if hovered.is_some_and(|pos| slot_rect.contains(pos)) {
            palette.accent_hover
        } else {
            palette.dim
        };
        painter.rect_filled(bar, CornerRadius::same(2), color);
        if let Some(label) = labels.get(index).filter(|label| !label.is_empty()) {
            painter.text(
                pos2(center, baseline + 4.0),
                egui::Align2::CENTER_TOP,
                label,
                theme::regular(11.5),
                palette.secondary,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::model::Page;

    #[test]
    fn the_stats_page_survives_a_restart_encoding() {
        assert_eq!(Page::Stats.encode(), "stats");
        assert_eq!(Page::decode("stats"), Some(Page::Stats));
        assert_eq!(Page::decode(&Page::Stats.encode()), Some(Page::Stats));
    }
}
