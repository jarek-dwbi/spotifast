//! A person's profile: their picture and name, how many follow them, their
//! public playlists and, when they share them, the artists they played
//! lately. Read from the profile view Spotify's own apps show.

use crate::app::App;
use crate::i18n::{gettext, ngettext};
use crate::model::{Action, Loadable, Page};
use crate::session_reads::ProfilePage;
use crate::theme;
use crate::util;

use super::collection::{Hero, HeroImages, hero};
use super::widgets::{self, CardCover};

pub fn show(app: &mut App, ui: &mut egui::Ui, id: &str) {
    if !app.profile_pages.contains_key(id) {
        app.ensure_loaded(Page::Profile(id.to_string()));
    }
    let page = match app.profile_pages.get(id) {
        Some(Loadable::Loaded(page)) => page.clone(),
        Some(Loadable::Failed(error)) => {
            let error = error.clone();
            ui.add_space(16.0);
            widgets::error_row(ui, app, &error, Some(Page::Profile(id.to_string())));
            return;
        }
        _ => {
            ui.add_space(16.0);
            widgets::skeleton_cards(ui, &app.palette, app.locale, 6, true);
            return;
        }
    };
    profile_hero(app, ui, id, &page);
    let palette = app.palette;
    let locale = app.locale;

    ui.add_space(12.0);
    theme::section_title(ui, &palette, &gettext(locale, "Public playlists"));
    ui.add_space(4.0);
    if page.playlists.is_empty() {
        theme::text(
            ui,
            gettext(locale, "No public playlists."),
            theme::regular(13.0),
            palette.secondary,
        );
        ui.add_space(12.0);
    } else {
        widgets::grid(ui, |ui| {
            for playlist in &page.playlists {
                let owner = playlist
                    .owner
                    .as_deref()
                    .filter(|owner| Some(*owner) != page.name.as_deref())
                    .map(|owner| gettext(locale, "By {name}").replace("{name}", owner))
                    .unwrap_or_default();
                let card = widgets::card(
                    ui,
                    app,
                    playlist.image_url.as_deref(),
                    &playlist.name,
                    &owner,
                    CardCover::default(),
                );
                if card.clicked {
                    app.actions
                        .push(Action::Open(Page::Playlist(playlist.id().to_string())));
                }
            }
        });
        ui.add_space(12.0);
    }

    if !page.artists.is_empty() {
        theme::section_title(ui, &palette, &gettext(locale, "Recently played artists"));
        ui.add_space(4.0);
        widgets::grid(ui, |ui| {
            for artist in &page.artists {
                let card = widgets::card(
                    ui,
                    app,
                    artist.image_url.as_deref(),
                    &artist.name,
                    &gettext(locale, "Artist"),
                    CardCover {
                        circular: true,
                        ..CardCover::default()
                    },
                );
                if card.clicked {
                    app.actions
                        .push(Action::Open(Page::Artist(artist.id().to_string())));
                }
            }
        });
    }
}

fn profile_hero(app: &mut App, ui: &mut egui::Ui, id: &str, page: &ProfilePage) {
    let locale = app.locale;
    let mine = app.user.as_ref().is_some_and(|user| user.id == id);
    let mut byline = Vec::new();
    if let Some(count) = page.public_playlists_total {
        byline.push((
            ngettext(
                locale,
                "{count} public playlist",
                "{count} public playlists",
                u32::try_from(count).unwrap_or(u32::MAX),
            )
            .replace("{count}", &util::format_count(count)),
            None,
        ));
    }
    if let Some(count) = page.followers {
        byline.push((
            ngettext(
                locale,
                "{count} follower",
                "{count} followers",
                u32::try_from(count).unwrap_or(u32::MAX),
            )
            .replace("{count}", &util::format_count(count)),
            None,
        ));
    }
    if let Some(count) = page.following {
        byline.push((
            gettext(locale, "{count} following").replace("{count}", &util::format_count(count)),
            None,
        ));
    }
    let title = page.name.clone().unwrap_or_else(|| id.to_string());
    hero(
        app,
        ui,
        Hero {
            images: HeroImages {
                image: page.image_url.as_deref(),
                enlarged: page.image_url.as_deref(),
                ..HeroImages::default()
            },
            liked: false,
            kind: if mine {
                gettext(locale, "Your profile")
            } else {
                gettext(locale, "Profile")
            },
            title: &title,
            description: None,
            byline,
            byline_tooltip: None,
            avatar: None,
            round: true,
        },
    );
}
