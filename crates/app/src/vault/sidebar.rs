//! The sidebar: what to show, and the account at the bottom.

use gpui::base::Button as BaseButton;
use gpui::{
    AnyElement, Context, ElementId, FontWeight, InteractiveElement as _, IntoElement,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px, relative,
};
use rbw_desktop_core::{APP_NAME, ItemKind};
use rbw_desktop_ui::{
    ActiveTheme as _, ButtonStyle, IconName, Look, Opening, Popover, avatar, button, chrome, icon,
    menu_item, menu_separator, motion, nav_row, popover, row_focus_ring, scroll_area,
    section_label, selection_track, sidebar,
};

use super::{Filter, Lock, ShowGenerator, Sync, VaultView};
use crate::accounts;
use crate::secondary;
use crate::settings::{About, OpenSettings};

const KINDS: [(ItemKind, IconName, &str); 5] = [
    (ItemKind::Login, IconName::Key, "Logins"),
    (ItemKind::Card, IconName::Card, "Cards"),
    (ItemKind::Identity, IconName::Identity, "Identities"),
    (ItemKind::SecureNote, IconName::Note, "Notes"),
    (ItemKind::SshKey, IconName::Terminal, "SSH Keys"),
];

impl VaultView {
    /// GNOME's primary menu: the generator, Preferences and About, which a
    /// Mac has in its menu bar.
    fn render_main_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let (this, view) = (cx.entity().downgrade(), cx.entity());
        let menu = popover(
            "main-menu",
            self.main_menu_open,
            &self.main_menu_focus,
            "Main Menu",
        )
        .opening(Opening::Below)
        .on_dismiss(move |window, cx| {
            this.update(cx, |this, cx| this.close_main_menu(window, cx))
                .ok();
        })
        .when_shown(move |menu, _, cx| view.update(cx, |_, cx| Self::main_menu_items(menu, cx)));
        div()
            .relative()
            .pr(px(4.))
            .child(
                button("main-menu-button")
                    .icon(IconName::Menu)
                    .style(ButtonStyle::Flat)
                    .accessibility_label("Main Menu")
                    .on_click(cx.listener(|this, _, window, cx| {
                        if this.main_menu_open {
                            this.close_main_menu(window, cx);
                        } else {
                            this.main_menu_open = true;
                            window.focus(&this.main_menu_focus, cx);
                            cx.notify();
                        }
                    })),
            )
            .child(menu)
            .into_any_element()
    }

    fn main_menu_items(menu: Popover, cx: &mut Context<Self>) -> Popover {
        menu.child(
            menu_item("generator", "Password Generator")
                .on_click(Self::main_menu_choice(Box::new(ShowGenerator), cx)),
        )
        .child(menu_separator(cx))
        .child(
            menu_item("preferences", "Preferences")
                .on_click(Self::main_menu_choice(Box::new(OpenSettings), cx)),
        )
        .child(
            menu_item("about", format!("About {APP_NAME}"))
                .on_click(Self::main_menu_choice(Box::new(About), cx)),
        )
    }

    /// A main menu item's click: closes the menu, then does `action`.
    fn main_menu_choice(
        action: Box<dyn gpui::Action>,
        cx: &mut Context<Self>,
    ) -> impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static {
        cx.listener(move |this: &mut Self, _, window, cx| {
            this.close_main_menu(window, cx);
            window.dispatch_action(action.boxed_clone(), cx);
        })
    }

    fn close_main_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.main_menu_open = false;
        window.focus(&self.list_focus, cx);
        cx.notify();
    }

    /// Over the account, while its vault doesn't sync: since when, why, and
    /// another try.
    fn render_sync_trouble(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let trouble = self.sync_trouble.as_ref()?;
        let sync_now = button("sync-now")
            .label("Sync Now")
            .busy(self.syncing && !self.sync_quietly)
            .on_click(cx.listener(|this, _, window, cx| this.sync(&Sync, window, cx)));
        let theme = cx.theme();
        let block = div()
            // Its sentence wraps in the sidebar's width, which opening
            // doesn't tell it.
            .w(theme.metrics.sidebar_width)
            .px(theme.metrics.sidebar_padding + px(6.))
            .pt(px(10.))
            .pb(px(6.))
            .flex()
            .gap(px(8.))
            .child(
                div()
                    .flex_none()
                    .pt(px(1.))
                    .text_color(theme.colors.warning)
                    .child(icon(IconName::Warning)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(theme.metrics.small_text_size)
                    .line_height(relative(1.35))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(trouble.title.clone()),
                    )
                    .child(
                        div()
                            .text_color(theme.colors.text_secondary)
                            .child(trouble.reason),
                    )
                    .child(
                        div()
                            .mt(px(2.))
                            .ml(px(-2.))
                            .flex()
                            .child(sync_now.style(ButtonStyle::Link).size(px(22.))),
                    ),
            );
        motion::reveal("sync-trouble", self.sync_trouble_shown, block, window, cx)
    }

    /// Over the account, while the vault has items that the list can't show:
    /// how many, and where they are. Nothing can be done about them here, so
    /// it is as quiet as a caption.
    fn render_left_out(&self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme();
        let block = div()
            // as the sync trouble's
            .w(theme.metrics.sidebar_width)
            .px(theme.metrics.sidebar_padding + px(6.))
            .pt(px(10.))
            .pb(px(6.))
            .text_size(theme.metrics.small_text_size)
            .line_height(relative(1.35))
            .text_color(theme.colors.text_secondary)
            .child(self.left_out_note.clone());
        motion::reveal("left-out", self.left_out > 0, block, window, cx)
    }

    pub(super) fn render_sidebar(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let metrics = theme.metrics;
        let look = theme.look;
        let padding = metrics.sidebar_padding;
        // Only the kinds the vault holds are worth a row.
        let kinds: Vec<_> = KINDS
            .iter()
            .filter(|(kind, ..)| self.holds.kinds.contains(kind))
            .collect();

        let track = selection_track("sidebar-selection", Some(&row_id(&self.filter)), window, cx);
        let row = |icon, label: SharedString, filter: Filter, cx: &mut Context<Self>| {
            let selected = self.filter == filter;
            nav_row(row_id(&filter), icon, label, selected)
                .track(&track)
                .on_click(cx.listener(move |this, _, _, cx| this.set_filter(filter.clone(), cx)))
                .into_any_element()
        };

        let header = match look {
            Look::MacOs => chrome::traffic_lights(cx).unwrap_or_else(|| div().into_any_element()),
            Look::Gnome => {
                let main_menu = self.render_main_menu(cx);
                chrome::drag_region(
                    "sidebar-header",
                    div()
                        .relative()
                        .flex_none()
                        .px(padding)
                        .h(metrics.toolbar_height)
                        .flex()
                        .items_center()
                        .child(
                            div()
                                .absolute()
                                .inset_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .font_weight(FontWeight::BOLD)
                                .child("Vault"),
                        )
                        .children(chrome::window_buttons(chrome::Side::Start, window, cx))
                        .child(div().flex_1())
                        .child(main_menu),
                    window,
                    cx,
                )
                .into_any_element()
            }
        };

        let mut rows = vec![
            row(IconName::Grid, "All Items".into(), Filter::All, cx),
            row(IconName::Star, "Favorites".into(), Filter::Favorites, cx),
        ];
        if !kinds.is_empty() {
            rows.push(section_label("Types", cx).into_any_element());
        }
        for (kind, icon, label) in kinds {
            rows.push(row(*icon, (*label).into(), Filter::Kind(*kind), cx));
        }
        if !self.folders.is_empty() {
            rows.push(section_label("Folders", cx).into_any_element());
        }
        for folder in &self.folders {
            let filter = Filter::Folder(folder.id.clone());
            rows.push(row(
                IconName::Folder,
                folder.name.clone().into(),
                filter,
                cx,
            ));
        }
        // Where the items no folder holds are, once there are folders.
        if !self.folders.is_empty() && self.holds.unfiled {
            rows.push(row(
                IconName::Folder,
                "No Folder".into(),
                Filter::NoFolder,
                cx,
            ));
        }

        let name = accounts::name(&self.account);
        let shown = if accounts::signing_out(&self.account.id, cx) {
            "Signing out…".to_string()
        } else {
            accounts::short_name(&self.account, &self.accounts)
        };
        let theme = cx.theme();
        let (hover, pressed, dim, separator) = (
            theme.colors.hover,
            theme.colors.fill,
            theme.colors.text_secondary,
            theme.colors.separator,
        );
        let switcher = BaseButton::new("account")
            .accessibility_label(format!("{name}, accounts"))
            .on_click(cx.listener(|this, _, window, cx| accounts::toggle(this, window, cx)))
            .flex_1()
            .min_w_0()
            .justify_start()
            .gap(px(8.))
            .p(px(6.))
            .rounded(px(10.))
            .hover(move |s| s.bg(hover))
            .active(move |s| s.bg(pressed))
            .focus_visible(row_focus_ring(cx))
            .when(self.account_menu_open, |b| b.bg(pressed))
            .child(avatar(&name, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .child(shown),
            );
        let menu = accounts::menu(self, &self.accounts, &self.account.id, Opening::Above, cx);
        // Rows scrolling under the account stop short of it; GNOME divides
        // a sidebar's bottom bar with a hairline across the sidebar.
        let account = div()
            .relative()
            .flex_none()
            .px(padding)
            .pt(px(4.))
            .pb(px(7.))
            .when(look == Look::Gnome, |d| {
                d.mt(px(2.)).pt(px(6.)).border_t_1().border_color(separator)
            })
            .flex()
            .items_center()
            .gap(px(2.))
            .child(switcher)
            .child(
                div().pr(px(4.)).text_color(dim).child(
                    button("lock")
                        .icon(IconName::Lock)
                        .style(ButtonStyle::Flat)
                        .size(px(26.))
                        .accessibility_label("Lock")
                        .shortcut(secondary!("l"))
                        .on_click(cx.listener(|this, _, window, cx| this.lock(&Lock, window, cx))),
                ),
            )
            .child(menu);

        let left_out = self.render_left_out(window, cx);
        let sync_trouble = self.render_sync_trouble(window, cx);
        sidebar("sidebar")
            .child(header)
            .child(
                scroll_area("sidebar-rows")
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .px(padding)
                    .children(rows),
            )
            .children(left_out)
            .children(sync_trouble)
            .child(account)
            .into_any_element()
    }
}

/// The sidebar's row that shows `filter`.
fn row_id(filter: &Filter) -> ElementId {
    match filter {
        Filter::All => "all".into(),
        Filter::Favorites => "favorites".into(),
        Filter::Kind(kind) => match kind {
            ItemKind::Login => "logins",
            ItemKind::Card => "cards",
            ItemKind::Identity => "identities",
            ItemKind::SecureNote => "notes",
            ItemKind::SshKey => "ssh-keys",
        }
        .into(),
        Filter::Folder(folder) => ElementId::Name(format!("folder-{}", folder.0).into()),
        Filter::NoFolder => "no-folder".into(),
    }
}
