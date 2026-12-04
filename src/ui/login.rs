use super::*;
impl ChatWindow {
    pub(super) fn login_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let operation = self.view.login.operation.as_ref();
        let busy = operation.is_some_and(|op| !op.terminal());
        let uncertain = self
            .view
            .local
            .login
            .as_ref()
            .is_some_and(|a| a.operation.is_none());
        let mut panel = div()
            .w_full()
            .min_h_full()
            .p_6()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_4()
            .child(div().text_2xl().child("Sign in to WeChat"))
            .child(
                div().text_sm().text_color(rgb(MUTED)).child(
                    operation
                        .map(|op| op.label())
                        .unwrap_or("Use your saved session or scan a QR code with your phone."),
                ),
            );
        if let Some(qr) = &self.login_image {
            panel = panel.child(
                div().p_4().bg(rgb(0xffffff)).child(
                    img(qr.clone())
                        .w(px(288.))
                        .h(px(288.))
                        .object_fit(ObjectFit::Contain),
                ),
            );
        }
        if !busy {
            panel = panel.child(
                button(
                    "login-auto",
                    if uncertain {
                        "Resume sign-in request"
                    } else {
                        "Sign in"
                    },
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.command(Command::Login { qr: false });
                    cx.notify();
                })),
            );
            if !uncertain {
                panel = panel.child(button("login-qr", "Use a QR code").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.command(Command::Login { qr: true });
                        cx.notify();
                    },
                )));
            }
        }
        if busy {
            panel = panel.child(
                button("login-cancel", "Cancel sign-in").on_click(cx.listener(|this, _, _, cx| {
                    this.command(Command::CancelLogin);
                    cx.notify();
                })),
            );
        }
        let panel = panel.child(
            div()
                .max_w(px(480.))
                .text_sm()
                .text_color(rgb(0xc4746e))
                .child(self.view.error.clone().unwrap_or_default()),
        );
        div()
            .id("login-scroll")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .child(panel)
            .into_any_element()
    }
}
