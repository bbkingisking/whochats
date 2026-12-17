use super::*;
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::{WindowExt, button::ButtonVariant, list::ListItem, menu::DropdownMenu};
use std::{cell::Cell, rc::Rc};

#[derive(IntoElement)]
struct ProfileRow(ListItem);

impl Styled for ProfileRow {
    fn style(&mut self) -> &mut StyleRefinement {
        self.0.style()
    }
}
impl InteractiveElement for ProfileRow {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.0.interactivity()
    }
}
impl Selectable for ProfileRow {
    fn selected(self, selected: bool) -> Self {
        Self(self.0.selected(selected))
    }
    fn is_selected(&self) -> bool {
        self.0.is_selected()
    }
}
impl RenderOnce for ProfileRow {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.0
    }
}
impl DropdownMenu for ProfileRow {}

impl ChatWindow {
    pub(super) fn profile_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let username = self
            .view
            .account
            .as_ref()
            .and_then(|a| a.own_username.as_deref());
        let name = self
            .view
            .profile_name
            .as_deref()
            .or_else(|| {
                let id = username?;
                self.view
                    .chats
                    .iter()
                    .find(|c| c.id == id)
                    .map(|c| c.title())
            })
            .or(username)
            .unwrap_or("Me")
            .to_owned();

        let avatar = match username {
            Some(id) => self.contact_avatar(id, &name, 38.),
            None => Avatar::new().name(name.clone()).size(px(38.)),
        }
        .rounded_lg();
        let row = ListItem::new("profile")
            .accessibility_label(name.clone())
            .w_full()
            .h(px(72.))
            .p_0()
            .rounded_md()
            .child(
                div()
                    .h_full()
                    .p_3()
                    .flex()
                    .gap_3()
                    .items_center()
                    .cursor_pointer()
                    .child(avatar)
                    .when(
                        !self.sidebar_collapsed && !self.view.cached_startup,
                        |row| {
                            row.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_sm()
                                    .text_color(colors().text)
                                    .truncate()
                                    .child(name),
                            )
                        },
                    ),
            );
        let owner = cx.weak_entity();
        let account = self
            .view
            .account
            .as_ref()
            .filter(|a| a.authenticated)
            .map(|a| a.id.clone());
        ProfileRow(row).dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, cx| {
            let chat = owner.clone();
            let menu = menu.item(PopupMenuItem::new(crate::updates::label(cx)).on_click(
                move |_, _, cx| {
                    let _ = chat.update(cx, |chat, cx| {
                        chat.sidebar_collapsed = false;
                        cx.notify();
                    });
                    crate::updates::ask(cx);
                },
            ));
            let Some(account) = account.clone() else {
                return menu;
            };
            let owner = owner.clone();
            menu.item(
                PopupMenuItem::new("Log out")
                    .danger()
                    .on_click(move |_, window, cx| {
                        Self::confirm_logout(owner.clone(), account.clone(), window, cx);
                    }),
            )
        })
    }

    fn confirm_logout(owner: WeakEntity<Self>, account: String, window: &mut Window, cx: &mut App) {
        let delete = Rc::new(Cell::new(false));
        window.open_alert_dialog(cx, move |alert, _, _| {
            let toggle = delete.clone();
            let delete_local = delete.get();
            let owner = owner.clone();
            let account = account.clone();
            alert.title("Log out?")
                .description(div().flex().flex_col().gap_3()
                    .child("You’ll need to sign in again on this device.")
                    .child(div().debug_selector(|| "delete-local-option".into()).child(Checkbox::new("delete-local-data")
                        .label("Also delete all local data associated with this account")
                        .checked(delete_local)
                        .on_click(move |value, window, _| {
                            toggle.set(*value);
                            window.refresh();
                        })))
                    .when(delete_local, |body| body.child(div().text_sm().child(
                        "This permanently removes local history, drafts, unsent messages, cached media and saved credentials. Files you saved separately will remain."
                    ))))
                .show_cancel(true)
                .ok_text(if delete_local { "Log out and delete data" } else { "Log out" })
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, _, cx| {
                    owner.update(cx, |this, cx| {
                        let sent = this.command(Command::Logout { account: account.clone(), delete_local });
                        cx.notify();
                        sent
                    }).unwrap_or(true)
                })
        });
    }
}
