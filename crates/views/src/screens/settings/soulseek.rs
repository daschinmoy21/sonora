use gpui::prelude::*;
use gpui::{AnyElement, App, Context, Entity, SharedString, div};
use i18n::t;
use router::{Destination, navigate};
use state::{Sonora, Soulseek, SoulseekLogin, SoulseekStatus};
use ui::{ActiveTheme as _, Button, Field, Form, Input, Picker, Switch, Text};

use super::{Group, Row, SettingsView, Slot};

impl SettingsView {
    fn soulseek(&self, cx: &App) -> Entity<Soulseek> {
        Sonora::global(cx).soulseek.clone()
    }

    /// Whether a slskd sign-in is kept, which the account row then shows in place of the form.
    fn soulseek_signed_in(&self, cx: &App) -> bool {
        let soulseek = self.soulseek(cx);
        let soulseek = soulseek.read(cx);
        soulseek.account().is_some() && !matches!(soulseek.status(), SoulseekStatus::Unset)
    }

    /// The slskd sign-in, as the fields that take it or the account kept, then the switch for
    /// automatic picks.
    pub(super) fn soulseek_groups(&self, cx: &App) -> Vec<Group> {
        let account = match self.soulseek_signed_in(cx) {
            true => vec![Slot::SoulseekAccount],
            false => vec![
                Slot::SoulseekServer,
                Slot::SoulseekUsername,
                Slot::SoulseekPassword,
                Slot::SoulseekConnect,
            ],
        };
        vec![
            Group::untitled()
                .rows(account)
                .rows([Slot::SoulseekAutomatic]),
        ]
    }

    /// Where the sign-in stands, in words, for the status line under the account row.
    pub(super) fn soulseek_status(&self, cx: &App) -> SharedString {
        match self.soulseek(cx).read(cx).status() {
            SoulseekStatus::Unset => t!("common-not-connected"),
            SoulseekStatus::Checking => t!("soulseek-checking"),
            SoulseekStatus::Ready => t!("settings-soulseek-ready"),
            SoulseekStatus::Disconnected => t!("soulseek-disconnected"),
            SoulseekStatus::Failed(error) => t!("soulseek-unreachable", error = error.as_str()),
        }
    }

    /// One field of the sign-in, as a row whose field narrows before its label, with `detail`
    /// behind an info mark when it has one.
    fn soulseek_field(
        &self,
        id: &'static str,
        title: SharedString,
        detail: Option<SharedString>,
        input: &Entity<Input>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let row = Row::new(
            title,
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .justify_end()
                .child(
                    Form::new(id)
                        .flex_1()
                        .min_w_0()
                        .max_w(Picker::WIDE)
                        .field(Field::new(input, cx))
                        .on_submit(cx.listener(|this, _, _, cx| this.connect_soulseek(cx))),
                )
                .into_any_element(),
        )
        .yielding();
        match detail {
            Some(detail) => row.detail(detail),
            None => row,
        }
        .into_any_element()
    }

    pub(super) fn soulseek_server_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let input = self.soulseek_server.clone();
        self.soulseek_field(
            "settings-soulseek-server",
            t!("common-server-address"),
            Some(t!("settings-soulseek-server-detail")),
            &input,
            cx,
        )
    }

    pub(super) fn soulseek_username_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let input = self.soulseek_username.clone();
        self.soulseek_field(
            "settings-soulseek-username",
            t!("login-username-hint"),
            None,
            &input,
            cx,
        )
    }

    pub(super) fn soulseek_password_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let input = self.soulseek_password.clone();
        self.soulseek_field(
            "settings-soulseek-password",
            t!("login-password-hint"),
            None,
            &input,
            cx,
        )
    }

    /// The button that signs in with what the fields hold, and how the last try went.
    pub(super) fn soulseek_connect_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = *cx.theme();
        let status = self.soulseek(cx).read(cx).status().clone();
        let checking = status == SoulseekStatus::Checking;
        let note = match &status {
            SoulseekStatus::Unset => None,
            _ => Some(self.soulseek_status(cx)),
        };
        let color = match status {
            SoulseekStatus::Failed(_) => theme.status_error,
            _ => theme.muted_foreground,
        };
        let connect = Button::new("settings-soulseek-connect")
            .secondary()
            .small()
            .label(t!("settings-soulseek-connect"))
            .disabled(checking)
            .on_click(cx.listener(|this, _, _, cx| this.connect_soulseek(cx)));

        Row::new(
            t!("settings-soulseek"),
            div()
                .flex()
                .items_center()
                .gap_2()
                .children(note.map(|note| {
                    ui::spoken("settings-soulseek-note", note)
                        .max_w(Picker::WIDE)
                        .truncate()
                        .text_size(theme.text(Text::Small))
                        .text_color(color)
                }))
                .child(connect)
                .into_any_element(),
        )
        .detail(t!("settings-soulseek-detail"))
        .into_any_element()
    }

    /// The slskd kept, how it stands, and the buttons that open the Soulseek page and forget it.
    pub(super) fn soulseek_account_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let soulseek = self.soulseek(cx);
        let account = soulseek
            .read(cx)
            .account()
            .map(|(server, username)| {
                t!(
                    "settings-soulseek-signed-in",
                    username = username,
                    server = server
                )
            })
            .unwrap_or_default();
        let status = t!(
            "settings-soulseek-status",
            account = account.as_ref(),
            status = self.soulseek_status(cx).to_string()
        );
        let open = Button::new("settings-soulseek-open")
            .ghost()
            .small()
            .label(t!("settings-soulseek-open"))
            .on_click(|_, _, cx| navigate(Destination::Soulseek, cx));
        let forget = Button::new("settings-soulseek-forget")
            .outline()
            .small()
            .label(t!("settings-soulseek-forget"))
            .on_click(move |_, _, cx| soulseek.update(cx, |soulseek, cx| soulseek.forget(cx)));

        Row::new(
            t!("settings-soulseek"),
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(open)
                .child(forget)
                .into_any_element(),
        )
        .detail(t!("settings-soulseek-detail"))
        .status(status)
        .into_any_element()
    }

    pub(super) fn soulseek_automatic_row(&self, cx: &mut Context<Self>) -> AnyElement {
        let on = self.settings.read(cx).soulseek_automatic();
        Row::new(
            t!("settings-soulseek-automatic"),
            Switch::new("soulseek-automatic", on)
                .name(t!("settings-soulseek-automatic"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings
                        .update(cx, |settings, cx| settings.set_soulseek_automatic(!on, cx));
                }))
                .into_any_element(),
        )
        .detail(t!("settings-soulseek-automatic-detail"))
        .into_any_element()
    }

    /// Checks the address, username and password typed against slskd, which keeps them once
    /// slskd lets them in. An empty field is marked instead.
    fn connect_soulseek(&mut self, cx: &mut Context<Self>) {
        let fields = [
            &self.soulseek_server,
            &self.soulseek_username,
            &self.soulseek_password,
        ];
        let mut missing = false;
        for field in fields {
            let empty = field.read(cx).text().trim().is_empty();
            missing |= empty;
            field.update(cx, |input, cx| input.set_invalid(empty, cx));
        }
        if missing {
            return;
        }
        let login = SoulseekLogin {
            server: self.soulseek_server.read(cx).text().trim().to_owned(),
            username: self.soulseek_username.read(cx).text().trim().to_owned(),
            password: self.soulseek_password.read(cx).text().to_owned(),
        };
        self.soulseek(cx)
            .update(cx, |soulseek, cx| soulseek.connect(login, cx));
    }
}
