//! Centered Settings overlay (backdrop plus a 1120x760 card) combining all 9
//! `legacy` Settings tabs and the Herdr-style `Remote Hosts` management page.

use duthub_remote::ConnectionState;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::{
    Context, Div, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, TestSupportExt, Window, div,
    px,
};

use crate::components::{BtnVariant, btn, field, subtle};
use crate::i18n;
use crate::icons::icon;
use crate::inputs::{In, MediaField};
use crate::pages::{
    render_agent_settings, render_domains_page, render_flash_tools, render_mcp_settings,
    render_relay_boards, render_serial_settings, render_settings, render_tool_downloads,
    render_usb_debug, setting_row, settings_panel, tool_install_controls,
};
use crate::remote_ui::{AuthKindChoice, HostFormDraft, auth_badge, shell_badge};
use crate::settings_search;
use crate::theme::{MONO_FONT, Palette};
use crate::workbench::Workbench;

/// Navigation pages inside the Settings overlay sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsPage {
    Domains,
    Agent,
    Mcp,
    Flash,
    UsbDebug,
    Relay,
    Serial,
    Media,
    ToolDownloads,
    General,
    RemoteHosts,
    About,
}

/// Render the centered Settings overlay using real `gpui-kit` inputs and modular pages.
pub fn render_settings_overlay(
    w: &mut Workbench,
    page: SettingsPage,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> impl IntoElement {
    let query = w.settings_search.trim().to_owned();
    let nav_items: &[(&'static str, SettingsPage)] = &[
        ("nav-domains", SettingsPage::Domains),
        ("nav-agent", SettingsPage::Agent),
        ("nav-mcp", SettingsPage::Mcp),
        ("nav-flash", SettingsPage::Flash),
        ("nav-usb", SettingsPage::UsbDebug),
        ("nav-relay", SettingsPage::Relay),
        ("nav-serial", SettingsPage::Serial),
        ("nav-media", SettingsPage::Media),
        ("nav-tools", SettingsPage::ToolDownloads),
        ("nav-general", SettingsPage::General),
        ("nav-remote", SettingsPage::RemoteHosts),
        ("nav-about", SettingsPage::About),
    ];

    let sidebar_body = if query.is_empty() {
        let mut sidebar_items = div().flex().flex_col().gap(px(3.0));
        for &(id, target_page) in nav_items {
            let (ico, key) = settings_search::page_meta(target_page);
            let label = i18n::label(key);
            let active = page == target_page;
            sidebar_items = sidebar_items.child(
                div()
                    .id(id)
                    .test_support()
                    .w_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .bg(if active { p.raised } else { p.sidebar })
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(icon(ico).size(px(15.0)).text_color(if active {
                        p.accent
                    } else {
                        p.muted
                    }))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(if active { p.text } else { p.muted })
                            .child(label),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            this.open_settings_page(target_page);
                            cx.notify();
                        }),
                    ),
            );
        }
        sidebar_items.into_any_element()
    } else {
        let results = settings_search::search(&query);
        let count = results.len().to_string();
        let mut results_list = div()
            .id("settings-search-results")
            .test_support()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .child(
                div()
                    .px(px(10.0))
                    .pb(px(4.0))
                    .text_size(px(10.5))
                    .text_color(p.faint)
                    .child(i18n::message(
                        "settingsSearchResults",
                        &[("count", count.as_str())],
                    )),
            );
        for (index, entry) in results.iter().enumerate() {
            let target_page = entry.page;
            let (ico, title_key) = settings_search::page_meta(target_page);
            let show_page = entry.label_key != title_key;
            results_list = results_list.child(
                div()
                    .id(SharedString::from(format!("settings-search-hit-{index}")))
                    .test_support()
                    .w_full()
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(p.hover))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(icon(ico).size(px(14.0)).text_color(p.muted))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(1.0))
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(p.text)
                                    .overflow_hidden()
                                    .child(i18n::label(entry.label_key)),
                            )
                            .when(show_page, |el| {
                                el.child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(p.faint)
                                        .overflow_hidden()
                                        .child(i18n::label(title_key)),
                                )
                            }),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                            this.open_settings_page(target_page);
                            cx.notify();
                        }),
                    ),
            );
        }
        if results.is_empty() {
            results_list = results_list.child(
                div()
                    .px(px(10.0))
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(p.muted)
                    .child(i18n::label("settingsSearchNoResults")),
            );
        }
        results_list.into_any_element()
    };

    let search_val = w.settings_search.clone();
    let search_input = w
        .settings_text_field(
            In::CfgSearch,
            &search_val,
            i18n::label("searchSettings"),
            false,
            p,
            window,
            cx,
        )
        .prefix(icon("search").size(px(14.0)).text_color(p.muted));

    let page_title = i18n::label(settings_search::page_meta(page).1);

    let target_info = w.core.target();
    let content = match page {
        SettingsPage::Domains => render_domains_page(w, p, window, cx).into_any_element(),
        SettingsPage::Agent => render_agent_settings(w, p, window, cx).into_any_element(),
        SettingsPage::Mcp => render_mcp_settings(w, p, window, cx).into_any_element(),
        SettingsPage::Flash => render_flash_tools(w, p, window, cx).into_any_element(),
        SettingsPage::UsbDebug => render_usb_debug(w, p, window, cx).into_any_element(),
        SettingsPage::Relay => render_relay_boards(w, p, window, cx).into_any_element(),
        SettingsPage::Serial => render_serial_settings(w, p, window, cx).into_any_element(),
        SettingsPage::Media => render_media_page(w, p, window, cx).into_any_element(),
        SettingsPage::ToolDownloads => render_tool_downloads(w, p, window, cx).into_any_element(),
        SettingsPage::General => render_settings(w, p, window, cx).into_any_element(),
        SettingsPage::RemoteHosts => render_remote_hosts_page(w, p, window, cx).into_any_element(),
        SettingsPage::About => render_about_page(w, p, cx).into_any_element(),
    };

    div()
        .id("settings-overlay-root")
        .test_support()
        .absolute()
        .inset_0()
        .bg(p.backdrop)
        .flex()
        .items_center()
        .justify_center()
        .p(px(26.0))
        .occlude()
        .child(
            div()
                .w(px(1120.0))
                .max_w_full()
                .h(px(760.0))
                .max_h_full()
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .rounded(px(14.0))
                .shadow_lg()
                .flex()
                .overflow_hidden()
                .child(
                    div()
                        .w(px(260.0))
                        .flex_none()
                        .bg(p.sidebar)
                        .border_r_1()
                        .border_color(p.border)
                        .p(px(12.0))
                        .flex()
                        .flex_col()
                        .gap(px(10.0))
                        .child(search_input)
                        .child(sidebar_body),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .h_full()
                        .min_h(px(0.0))
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .h(px(52.0))
                                .flex_none()
                                .px(px(16.0))
                                .border_b_1()
                                .border_color(p.line)
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .child(
                                            div()
                                                .text_size(px(15.0))
                                                .font_weight(FontWeight(650.0))
                                                .text_color(p.text)
                                                .child(page_title),
                                        )
                                        .when(
                                            page != SettingsPage::RemoteHosts
                                                && target_info.is_remote,
                                            |el| {
                                                el.child(
                                                    div()
                                                        .px(px(8.0))
                                                        .py(px(2.0))
                                                        .rounded(px(4.0))
                                                        .bg(p.accent_weak)
                                                        .text_xs()
                                                        .text_color(p.accent)
                                                        .child(target_info.label.clone()),
                                                )
                                            },
                                        ),
                                )
                                .child(
                                    div()
                                        .id("btn-close-settings")
                                        .test_support()
                                        .w(px(30.0))
                                        .h(px(30.0))
                                        .rounded(px(7.0))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(p.hover))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .child(icon("x").size(px(16.0)).text_color(p.muted))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                                                this.close_settings();
                                                cx.notify();
                                            }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("settings-scroll-body")
                                .test_support()
                                .flex_1()
                                .min_h(px(0.0))
                                .overflow_y_scroll()
                                .px(px(28.0))
                                .py(px(18.0))
                                .child(
                                    div()
                                        .max_w(px(920.0))
                                        .w_full()
                                        .mx_auto()
                                        .flex()
                                        .flex_col()
                                        .child(content),
                                ),
                        ),
                ),
        )
}

fn render_media_page(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let ffmpeg_val = w.settings_input_value(In::Media(MediaField::Ffmpeg));
    let ffplay_val = w.settings_input_value(In::Media(MediaField::Ffplay));
    let listen_val = w.settings_input_value(In::Media(MediaField::Listen));

    let ffmpeg_in = w.settings_text_field(
        In::Media(MediaField::Ffmpeg),
        &ffmpeg_val,
        "ffmpeg",
        true,
        p,
        window,
        cx,
    );
    let ffplay_in = w.settings_text_field(
        In::Media(MediaField::Ffplay),
        &ffplay_val,
        "ffplay",
        true,
        p,
        window,
        cx,
    );
    let listen_in = w.settings_text_field(
        In::Media(MediaField::Listen),
        &listen_val,
        "127.0.0.1",
        true,
        p,
        window,
        cx,
    );

    let tools_panel = settings_panel(
        "eye",
        "FFmpeg & Capture Stream Settings",
        None,
        div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(field("FFmpeg", ffmpeg_in, None, p))
            .child(tool_install_controls(w, "ffmpeg", p, cx))
            .child(field("FFplay", ffplay_in, None, p))
            .child(field(i18n::label("listenAddress"), listen_in, None, p))
            .child(
                div().flex().justify_end().pt(px(4.)).child(
                    btn(
                        "save-media-tools",
                        i18n::label("save"),
                        BtnVariant::Primary,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let ffmpeg = this
                            .settings_input_value(In::Media(MediaField::Ffmpeg))
                            .trim()
                            .to_owned();
                        let ffplay = this
                            .settings_input_value(In::Media(MediaField::Ffplay))
                            .trim()
                            .to_owned();
                        let listen = this
                            .settings_input_value(In::Media(MediaField::Listen))
                            .trim()
                            .to_owned();
                        let mut next = this.settings.clone();
                        next.tools.capture.ffmpeg = ffmpeg;
                        next.tools.capture.ffplay = ffplay;
                        next.tools.capture.listen_ip = listen;
                        this.persist_settings(next);
                        this.form.drafts.remove(&In::Media(MediaField::Ffmpeg));
                        this.form.drafts.remove(&In::Media(MediaField::Ffplay));
                        this.form.drafts.remove(&In::Media(MediaField::Listen));
                        this.status_toast = Some(i18n::label("saved").to_owned());
                        cx.notify();
                    })),
                ),
            ),
        p,
    );

    let mut dut_rows = div().flex().flex_col().gap(px(8.0));
    if w.duts.is_empty() {
        dut_rows = dut_rows.child(subtle("No DUT capture bindings configured.", p));
    }
    for dut in &w.duts {
        let hdmi = if dut.media.hdmi.video.is_empty() {
            "unbound".to_owned()
        } else {
            dut.media.hdmi.video.clone()
        };
        let cam = if dut.media.camera.video.is_empty() {
            "unbound".to_owned()
        } else {
            dut.media.camera.video.clone()
        };
        dut_rows = dut_rows.child(
            div()
                .p(px(12.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(div().text_sm().text_color(p.text).child(dut.name.clone()))
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(format!("HDMI: {hdmi}")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(format!("Camera: {cam}")),
                ),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(i18n::label("deviceMonitor")),
        )
        .child(tools_panel)
        .child(dut_rows)
}

/// Herdr-style `Remote Hosts` management page with real `gpui-kit` inputs.
fn render_remote_hosts_page(
    w: &mut Workbench,
    p: &'static Palette,
    window: &mut Window,
    cx: &mut Context<Workbench>,
) -> Div {
    let active_target_id = w.core.target().id;
    let is_live = matches!(w.core.connection_state(), ConnectionState::Live { .. });
    let mut host_rows = div().flex().flex_col();

    let is_local_live = active_target_id == "local" && is_live;
    host_rows = host_rows.child(
        div()
            .py(px(12.0))
            .border_b_1()
            .border_color(p.line)
            .flex()
            .items_center()
            .justify_between()
            .gap(px(12.0))
            .child(
                div()
                    .id("remote-row-local")
                    .test_support()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .cursor_pointer()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(p.text)
                                    .child(i18n::label("remoteThisComputer")),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(p.muted)
                                    .child(w.local_hostname.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(i18n::label("localServerConnected")),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _: &MouseDownEvent, _w, cx| {
                            this.switch_to_local(cx);
                            cx.notify();
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_xs()
                            .text_color(if is_local_live { p.accent } else { p.muted })
                            .child(if is_local_live {
                                i18n::label("remoteConnected")
                            } else {
                                i18n::label("remoteConnect")
                            }),
                    )
                    .child(
                        btn(
                            "btn-restart-local-server",
                            i18n::label("remoteRestartServer"),
                            BtnVariant::Tiny,
                            p,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.restart_local_server(cx);
                            cx.notify();
                        })),
                    ),
            ),
    );

    for entry in w.hosts_file.hosts.clone() {
        let is_active = active_target_id == entry.id && is_live;
        let entry_connect = entry.clone();
        let entry_edit = entry.clone();
        let delete_id = entry.id.clone();
        host_rows = host_rows.child(
            div()
                .py(px(12.0))
                .border_b_1()
                .border_color(p.line)
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .id(SharedString::from(format!("remote-row-{}", entry.id)))
                        .test_support()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .cursor_pointer()
                        .child(
                            div()
                                .text_size(px(13.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(p.text)
                                .child(entry.label.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(p.muted)
                                .child(entry.address.clone()),
                        )
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, _: &MouseDownEvent, _w, cx| {
                                this.initiate_remote_connect(entry_connect.clone(), cx);
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .text_xs()
                                .text_color(if is_active { p.accent } else { p.muted })
                                .child(if is_active {
                                    i18n::label("remoteConnected")
                                } else {
                                    i18n::label("remoteSaved")
                                }),
                        )
                        .child(
                            btn(
                                SharedString::from(format!("remote-edit-{}", entry.id)),
                                i18n::label("remoteEdit"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.host_form = HostFormDraft::from_entry(&entry_edit);
                                    this.host_form_open = true;
                                    this.form.drafts.remove(&In::HostName);
                                    this.form.drafts.remove(&In::HostAddress);
                                    this.form.drafts.remove(&In::HostKeyPath);
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            btn(
                                SharedString::from(format!("remote-remove-{}", entry.id)),
                                i18n::label("remoteRemove"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .text_color(p.red)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.delete_saved_host(&delete_id);
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        );
    }

    let form_panel = if w.host_form_open {
        let label_val = w.host_form.label.clone();
        let addr_val = w.host_form.address.clone();
        let key_val = w.host_form.key_path.clone();
        let auth_kind = w.host_form.auth_kind;
        let shell_label = shell_badge(w.host_form.shell);
        let auth_label = match auth_kind {
            AuthKindChoice::Agent => "SSH Agent / Default Keys",
            AuthKindChoice::KeyFile => "Private Key File",
            AuthKindChoice::Password => "Password",
        };
        let label_in = w.settings_text_field(
            In::HostName,
            &label_val,
            "Build Lab Bench",
            false,
            p,
            window,
            cx,
        );
        let addr_in = w.settings_text_field(
            In::HostAddress,
            &addr_val,
            "ssh://ops@192.168.1.175:22",
            true,
            p,
            window,
            cx,
        );
        let key_in = (auth_kind == AuthKindChoice::KeyFile).then(|| {
            w.settings_text_field(
                In::HostKeyPath,
                &key_val,
                "C:\\Users\\...\\.ssh\\id_ed25519",
                true,
                p,
                window,
                cx,
            )
        });

        Some(
            div()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.accent)
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(field(i18n::label("remoteLabelField"), label_in, None, p))
                .child(field(i18n::label("remoteAddressField"), addr_in, None, p))
                .when_some(key_in, |el, k| {
                    el.child(field(i18n::label("remoteKeyPathField"), k, None, p))
                })
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            btn(
                                "btn-cycle-auth",
                                format!("{}: {auth_label}", i18n::label("remoteAuthField")),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.host_form.cycle_auth();
                                cx.notify();
                            })),
                        )
                        .child(
                            btn(
                                "btn-cycle-shell",
                                format!("{}: {shell_label}", i18n::label("remoteShellField")),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.host_form.cycle_shell();
                                cx.notify();
                            })),
                        )
                        .child(div().flex_1())
                        .child(
                            btn(
                                "btn-cancel-host",
                                i18n::label("remoteCancel"),
                                BtnVariant::Tiny,
                                p,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.host_form_open = false;
                                cx.notify();
                            })),
                        )
                        .child(
                            btn(
                                "btn-save-host",
                                i18n::label("remoteSaveHost"),
                                BtnVariant::TinyPrimary,
                                p,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_host_form();
                                cx.notify();
                            })),
                        ),
                ),
        )
    } else {
        None
    };

    let ssh_socket = if cfg!(windows) {
        "default (OpenSSH / Pageant)".to_owned()
    } else {
        std::env::var("SSH_AUTH_SOCK").unwrap_or_else(|_| "default".to_owned())
    };

    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .text_size(px(21.0))
                        .font_weight(FontWeight::BOLD)
                        .text_color(p.text)
                        .child(i18n::label("remoteHostsTitle")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(p.muted)
                        .child(i18n::label("remoteHostsSubtitle")),
                ),
        )
        .child(
            div()
                .pt(px(8.0))
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(i18n::label("remoteHostsSection")),
        )
        .child(host_rows)
        .child(
            div()
                .pt(px(6.0))
                .flex()
                .items_center()
                .gap(px(8.0))
                .child(
                    btn(
                        "btn-open-add-remote",
                        i18n::label("switcherAddRemote"),
                        BtnVariant::Tiny,
                        p,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.host_form = HostFormDraft::default();
                        this.host_form_open = !this.host_form_open;
                        this.form.drafts.remove(&In::HostName);
                        this.form.drafts.remove(&In::HostAddress);
                        this.form.drafts.remove(&In::HostKeyPath);
                        cx.notify();
                    })),
                )
                .child(subtle(i18n::label("remoteLocalScopeNote"), p)),
        )
        .when_some(form_panel, gpui_kit::ParentElement::child)
        .child(
            div()
                .pt(px(12.0))
                .text_size(px(13.5))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(p.text)
                .child(i18n::label("remoteSshSection")),
        )
        .child(setting_row(
            i18n::label("remoteSshAgent"),
            auth_badge(&duthub_remote::AuthPreference::Agent),
            subtle("OpenSSH / Agent", p),
            p,
        ))
        .child(setting_row(
            i18n::label("remoteSshAgentSocket"),
            "Active SSH agent endpoint",
            div()
                .text_xs()
                .font_family(MONO_FONT)
                .text_color(p.muted)
                .child(ssh_socket),
            p,
        ))
}

fn render_about_page(w: &mut Workbench, p: &'static Palette, cx: &mut Context<Workbench>) -> Div {
    let status = w.core.daemon_status().ok();
    let host_line = w.core.host_info().map_or_else(
        || w.core.target().label,
        |h| {
            let lan = h
                .lan_ip
                .as_deref()
                .map_or_else(String::new, |ip| format!(" · LAN {ip}"));
            format!("{} ({}/{}{lan})", h.hostname, h.os, h.arch)
        },
    );
    let sandbox_line = w.cached_sandbox_status(cx).map_or_else(
        || "unknown".to_owned(),
        |s| {
            format!(
                "{} (supported={})",
                s.tier.as_deref().unwrap_or(s.backend.as_str()),
                s.supported
            )
        },
    );
    let details = format!(
        "Duthub v{}\nTarget Daemon: {host_line}\nOS Sandbox: {sandbox_line}\nConfig Dir: {}\nWork Dir: {}\nActive Sessions: {}\nConnected Clients: {}",
        env!("CARGO_PKG_VERSION"),
        w.core.local_config_dir().display(),
        w.core.local_workdir().display(),
        status.as_ref().map_or(0, |s| s.active_sessions),
        status.as_ref().map_or(0, |s| s.connected_clients),
    );
    div()
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(21.0))
                .font_weight(FontWeight::BOLD)
                .text_color(p.text)
                .child(i18n::label("aboutTitle")),
        )
        .child(
            div()
                .p(px(14.0))
                .rounded(px(8.0))
                .bg(p.surface)
                .border_1()
                .border_color(p.border)
                .font_family(MONO_FONT)
                .text_xs()
                .text_color(p.text)
                .child(details),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(p.text)
                        .child(i18n::label("aboutThirdPartyLicenses")),
                )
                .child(
                    div()
                        .id("about-licenses")
                        .rounded(px(8.0))
                        .bg(p.surface)
                        .border_1()
                        .border_color(p.border)
                        .overflow_hidden()
                        .flex()
                        .flex_col()
                        // The complete notice texts stay embedded in the executable and expand on demand.
                        .children(crate::licenses::BUNDLED_LICENSES.iter().enumerate().map(
                            |(idx, entry)| {
                                let expanded = w.settings_ui.expanded_license == Some(idx);
                                div()
                                    .flex()
                                    .flex_col()
                                    .when(idx > 0, |d| d.border_t_1().border_color(p.line))
                                    .child(
                                        div()
                                            .id(("about-license", idx))
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(8.0))
                                            .px(px(12.0))
                                            .py(px(8.0))
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(p.hover))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.settings_ui.toggle_license(idx);
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child(
                                                        icon(if expanded {
                                                            "chevron-down"
                                                        } else {
                                                            "chevron-right"
                                                        })
                                                        .size(px(13.0))
                                                        .text_color(p.muted),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(p.text)
                                                            .child(entry.component),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(p.muted)
                                                    .child(entry.license),
                                            ),
                                    )
                                    .when(expanded, |d| {
                                        d.child(
                                            div()
                                                .id(("about-license-text", idx))
                                                .min_h(px(0.0))
                                                .max_h(px(220.0))
                                                .overflow_y_scroll()
                                                .px(px(12.0))
                                                .py(px(10.0))
                                                .border_t_1()
                                                .border_color(p.line)
                                                .font_family(MONO_FONT)
                                                .text_xs()
                                                .text_color(p.muted)
                                                .child(entry.text),
                                        )
                                    })
                            },
                        )),
                ),
        )
}
