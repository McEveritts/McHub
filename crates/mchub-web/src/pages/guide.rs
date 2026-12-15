//! Device setup & "TV & App Setup" guide with one-click watch address copy and TV code sign-in.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::copy_to_clipboard;
use crate::components::Chip;
use crate::icons::{Icon, IconName};

#[derive(Clone, Copy)]
enum GuideStep {
    Plain(&'static str),
    WithAddress {
        before: &'static str,
        after: &'static str,
    },
}

struct SetupCard {
    slug: &'static str,
    name: &'static str,
    short_name: &'static str,
    subtitle: &'static str,
    icon: IconName,
    connect_label: Option<(&'static str, &'static str)>,
    is_web_browser: bool,
    steps: [GuideStep; 3],
    tip: &'static str,
}

const DEVICE_CARDS: [SetupCard; 6] = [
    SetupCard {
        slug: "apple-tv",
        name: "Apple TV",
        short_name: "Apple TV",
        subtitle: "Recommended app: Swiftfin or Infuse",
        icon: IconName::TvMinimalPlay,
        connect_label: Some(("Connect this Apple TV", "Connect an Apple TV")),
        is_web_browser: false,
        steps: [
            GuideStep::Plain(
                "Open the App Store on your Apple TV and install Swiftfin (or Infuse).",
            ),
            GuideStep::WithAddress {
                before: "Choose Add Server and type this address: ",
                after: "",
            },
            GuideStep::Plain(
                "Select Quick Connect on your TV, then tap Connect this Apple TV to enter the 6‑digit code.",
            ),
        ],
        tip: "Swiftfin is free and works with TV code sign-in. Infuse is another great Apple TV app if you prefer signing in with your username and password.",
    },
    SetupCard {
        slug: "roku",
        name: "Roku",
        short_name: "Roku",
        subtitle: "Roku TV · Streaming Stick · Ultra",
        icon: IconName::Cast,
        connect_label: Some(("Connect this Roku", "Connect a Roku TV")),
        is_web_browser: false,
        steps: [
            GuideStep::Plain(
                "Open Streaming Channels on your Roku and search for the official Jellyfin app.",
            ),
            GuideStep::WithAddress {
                before: "On the first setup screen, type this address: ",
                after: "",
            },
            GuideStep::Plain(
                "Choose Quick Connect on your TV, then tap Connect this Roku to approve the 6‑digit code.",
            ),
        ],
        tip: "Once connected, your Roku stays signed in so you only have to type the address once.",
    },
    SetupCard {
        slug: "fire-tv",
        name: "Amazon Fire TV",
        short_name: "Fire TV",
        subtitle: "Fire TV Stick · Fire TV Cube",
        icon: IconName::Flame,
        connect_label: Some(("Connect this Fire TV", "Connect an Amazon Fire TV")),
        is_web_browser: false,
        steps: [
            GuideStep::Plain(
                "Open the Amazon Appstore on your Fire TV and install Jellyfin for Fire TV.",
            ),
            GuideStep::WithAddress {
                before: "Type this address on the server screen: ",
                after: "",
            },
            GuideStep::Plain(
                "Pick Quick Connect on your TV, then tap Connect this Fire TV to enter the 6‑digit code.",
            ),
        ],
        tip: "If surround sound feels quiet on a soundbar, open Jellyfin Settings → Playback and switch Audio Output to Direct.",
    },
    SetupCard {
        slug: "google-tv",
        name: "Google TV & Android TV",
        short_name: "Google TV",
        subtitle: "Chromecast · Sony / TCL / Hisense · Shield",
        icon: IconName::Monitor,
        connect_label: Some(("Connect this TV", "Connect a Google TV or Android TV")),
        is_web_browser: false,
        steps: [
            GuideStep::Plain(
                "Open the Google Play Store on your TV and install Jellyfin for Android TV.",
            ),
            GuideStep::WithAddress {
                before: "Type this full address (including https://): ",
                after: "",
            },
            GuideStep::Plain(
                "Choose Quick Connect on your TV, then tap Connect this TV and enter the 6‑digit code.",
            ),
        ],
        tip: "If a movie ever looks slightly choppy, turn on Refresh Rate Switching in the app's playback settings.",
    },
    SetupCard {
        slug: "iphone-ipad",
        name: "iPhone & iPad",
        short_name: "iPhone & iPad",
        subtitle: "Swiftfin or Jellyfin from the App Store",
        icon: IconName::Smartphone,
        connect_label: Some(("Connect this device", "Connect an iPhone or iPad")),
        is_web_browser: false,
        steps: [
            GuideStep::Plain("Install Swiftfin (or the official Jellyfin app) from the App Store."),
            GuideStep::WithAddress {
                before: "Tap Add Server and enter this address: ",
                after: "",
            },
            GuideStep::Plain(
                "Sign in with your username and password, or use Quick Connect from another device.",
            ),
        ],
        tip: "Using Swiftfin on iPhone and iPad gives smoother playback and simpler controls for movies and shows.",
    },
    SetupCard {
        slug: "computer",
        name: "Computer / Web Browser",
        short_name: "Computer",
        subtitle: "Mac · Windows · Chromebook",
        icon: IconName::Globe,
        connect_label: None,
        is_web_browser: true,
        steps: [
            GuideStep::WithAddress {
                before: "Open this address in Chrome, Safari, or Edge: ",
                after: "",
            },
            GuideStep::Plain("Sign in with the same username and password you use here."),
            GuideStep::Plain("Bookmark the page so you can jump straight to your shows anytime."),
        ],
        tip: "For the smoothest picture and sound on Mac or Windows, you can also install the free Jellyfin Media Player desktop app.",
    },
];

fn is_narrow_phone() -> bool {
    web_sys::window()
        .and_then(|w| w.match_media("(max-width: 599px)").ok().flatten())
        .is_some_and(|m| m.matches())
}

fn scroll_guide_card(slug: &str) {
    let id = format!("guide-card-{slug}");
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(&id))
    {
        if el.tag_name().eq_ignore_ascii_case("details") {
            let _ = el.set_attribute("open", "");
        }
        let opts = web_sys::ScrollIntoViewOptions::new();
        opts.set_block(web_sys::ScrollLogicalPosition::Start);
        el.scroll_into_view_with_scroll_into_view_options(&opts);
        if let Ok(html) = el.dyn_into::<web_sys::HtmlElement>() {
            let _ = html.focus();
        }
    }
}

#[component]
pub fn GuidePage() -> impl IntoView {
    let ctx = crate::app();
    let copied = RwSignal::new(false);
    let copy_seq = RwSignal::new(0u64);

    let effective_jf_url = Memo::new(move |_| {
        let from_session = ctx
            .session
            .with(|s| s.as_ref().and_then(|x| x.jellyfin_public_url.clone()));
        let from_config = ctx
            .config
            .with(|c| c.as_ref().and_then(|x| x.jellyfin_public_url.clone()));
        let is_demo = ctx
            .config
            .with(|c| c.as_ref().map(|x| x.demo_mode).unwrap_or(false));
        match from_session.or(from_config) {
            Some(url) => (url, false),
            None if is_demo => ("https://watch.example.com".to_string(), true),
            None => (String::new(), false),
        }
    });

    let copy_url = move |_| {
        let (url, is_demo_placeholder) = effective_jf_url.get_untracked();
        if url.is_empty() || is_demo_placeholder {
            return;
        }
        let seq = copy_seq.get_untracked().wrapping_add(1);
        copy_seq.set(seq);
        spawn_local(async move {
            if copy_to_clipboard(&url).await {
                let _ = copied.try_set(true);
                ctx.show_toast("ok", "Watch address copied.");
                TimeoutFuture::new(2_500).await;
                if copy_seq.try_get_untracked() == Some(seq) {
                    let _ = copied.try_set(false);
                }
            } else {
                ctx.show_toast(
                    "warn",
                    "Copy blocked — select and copy the address manually.",
                );
            }
        });
    };

    let narrow_phone = RwSignal::new(is_narrow_phone());
    crate::dialog::use_debounced_resize(100, move || {
        let next = is_narrow_phone();
        if narrow_phone.try_get_untracked() != Some(next) {
            let _ = narrow_phone.try_set(next);
        }
    });

    let render_step = move |step: GuideStep, is_web: bool| {
        match step {
            GuideStep::Plain(text) => view! { <li><span class="mh-guide-step-text">{text}</span></li> }.into_any(),
            GuideStep::WithAddress { before, after } => view! {
                <li>
                    <span class="mh-guide-step-text">
                        {move || {
                            let (url, is_demo) = effective_jf_url.get();
                            if url.is_empty() {
                                return if is_web {
                                    view! {
                                        <span>"Ask your host for the watch address, then open it in Chrome, Safari, or Edge."</span>
                                    }
                                    .into_any()
                                } else {
                                    view! {
                                        <span>"Ask your host for the watch address and enter it here."</span>
                                    }
                                    .into_any()
                                };
                            }
                            if is_demo {
                                return view! {
                                    <>
                                        <span>{before}</span>
                                        <code class="mh-guide-addr-static">{url}</code>
                                        <span>{after}</span>
                                    </>
                                }
                                .into_any();
                            }
                            view! {
                                <>
                                    <span>{before}</span>
                                    <button
                                        type="button"
                                        class="mh-guide-addr-chip"
                                        data-tone=move || if copied.get() { "ok" } else { "" }
                                        aria-label="Copy watch address"
                                        on:click=copy_url
                                    >
                                        <span class="mh-guide-addr-chip-text">{url}</span>
                                        {move || if copied.get() {
                                            view! { <Icon name=IconName::Check class="af-icon--sm" /> }.into_any()
                                        } else {
                                            view! { <Icon name=IconName::Copy class="af-icon--sm" /> }.into_any()
                                        }}
                                    </button>
                                    <span>{after}</span>
                                </>
                            }
                            .into_any()
                        }}
                    </span>
                </li>
            }
            .into_any(),
        }
    };

    view! {
        <section class="af-page mh-guide" data-ui="v2">
            <header class="af-v2-page-head">
                <div class="af-v2-page-head-copy">
                    <h1 class="af-v2-page-title">"TV & App Setup"</h1>
                    <p class="af-v2-lede">
                        "Connect your TV, phone, or computer in under a minute."
                    </p>
                </div>
                <div class="af-v2-page-actions">
                    <button
                        type="button"
                        class="af-v2-btn-primary"
                        on:click=move |_| ctx.quick_connect_open.set(true)
                    >
                        <Icon name=IconName::Tv class="af-icon--sm" />
                        <span>"Connect a TV"</span>
                    </button>
                </div>
            </header>

            <section class="af-v2-panel af-v2-panel--pad mh-guide-server">
                <div class="af-v2-section-head">
                    <h2 class="af-v2-section-title">"Watch address"</h2>
                    {move || {
                        let (_, is_demo_placeholder) = effective_jf_url.get();
                        is_demo_placeholder.then(|| view! { <Chip tone="neutral" xs=true>"Demo address"</Chip> })
                    }}
                </div>
                <p class="af-v2-hint">
                    "Enter this exact address when a TV or phone app asks where your library lives."
                </p>
                {move || {
                    let (url, is_demo_placeholder) = effective_jf_url.get();
                    if url.is_empty() {
                        return view! {
                            <div class="mh-guide-url-bar">
                                <span class="af-v2-section-meta">
                                    "The watch address hasn't been added yet — ask your host for the link."
                                </span>
                            </div>
                        }
                        .into_any();
                    }
                    let open_href = (!is_demo_placeholder).then_some(url.clone());
                    let qr_svg = (!is_demo_placeholder)
                        .then(|| qr::encode_svg(&url))
                        .flatten();
                    view! {
                        <div class="mh-guide-server-body">
                            <div class="mh-guide-server-main">
                                <div class="mh-guide-url-bar">
                                    <code class="mh-guide-url-code">{url.clone()}</code>
                                    // A demo placeholder gets no actions: the hint below says
                                    // Copy and the QR code appear once a real address is set.
                                    {open_href.map(|href| view! {
                                    <div class="af-v2-toolbar-group">
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-tone=move || if copied.get() { "ok" } else { "accent" }
                                            on:click=copy_url
                                        >
                                            {move || {
                                                if copied.get() {
                                                    view! {
                                                        <Icon name=IconName::Check class="af-icon--sm" />
                                                        <span>"Copied"</span>
                                                    }
                                                    .into_any()
                                                } else {
                                                    view! {
                                                        <Icon name=IconName::Copy class="af-icon--sm" />
                                                        <span>"Copy address"</span>
                                                    }
                                                    .into_any()
                                                }
                                            }}
                                        </button>
                                        <a
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            href=href
                                            target="_blank"
                                            rel="noopener noreferrer"
                                        >
                                            <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                            <span>"Open in browser"</span>
                                        </a>
                                    </div>
                                    })}
                                </div>
                                {is_demo_placeholder.then(|| view! {
                                    <p class="af-v2-hint">
                                        "This is a demo placeholder. Once your host configures a watch address, Copy and a scannable QR code appear here."
                                    </p>
                                })}
                            </div>
                            {qr_svg.map(|(vb, path_d)| {
                                let label = format!("QR code for watch address {url}");
                                view! {
                                    <div class="mh-guide-qr">
                                        <svg
                                            class="mh-guide-qr-svg"
                                            viewBox=format!("0 0 {vb} {vb}")
                                            shape-rendering="crispEdges"
                                            role="img"
                                            aria-label=label
                                        >
                                            <rect class="mh-guide-qr-bg" x="0" y="0" width=vb height=vb />
                                            <path class="mh-guide-qr-fg" d=path_d />
                                        </svg>
                                        <span class="mh-guide-qr-caption">"Scan on phone"</span>
                                    </div>
                                }
                            })}
                        </div>
                    }
                    .into_any()
                }}
            </section>

            <section class="af-v2-section">
                <div class="af-v2-section-head">
                    <h2 class="af-v2-section-title">
                        "Pick your device"
                        <span class="af-v2-section-count">
                            {DEVICE_CARDS.len()}
                            <span class="af-sr-only">" devices"</span>
                        </span>
                    </h2>
                </div>

                // The section title already asks for the device; the chips need no
                // label of their own (the landmark keeps one for screen readers).
                <div class="mh-guide-jump-bar" role="navigation" aria-label="Jump to device setup">
                    <div class="mh-guide-jump-chips">
                        {DEVICE_CARDS
                            .into_iter()
                            .map(|card| {
                                let slug = card.slug;
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm mh-guide-jump-chip"
                                        on:click=move |_| scroll_guide_card(slug)
                                    >
                                        <Icon name=card.icon class="af-icon--sm" />
                                        <span>{card.short_name}</span>
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>
                </div>

                {move || {
                    let collapsible = narrow_phone.get();
                    view! {
                        <div class="mh-guide-grid">
                            {DEVICE_CARDS
                                .into_iter()
                                .enumerate()
                                .map(|(idx, card)| {
                                    let card_id = format!("guide-card-{}", card.slug);
                                    let is_web = card.is_web_browser;
                                    let s0 = card.steps[0];
                                    let s1 = card.steps[1];
                                    let s2 = card.steps[2];
                                    let connect_btn = card.connect_label.map(|(visible, aria)| {
                                        view! {
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm mh-guide-connect-btn"
                                                data-tone="accent"
                                                aria-label=aria
                                                on:click=move |_| ctx.quick_connect_open.set(true)
                                            >
                                                <Icon name=IconName::Tv class="af-icon--sm" />
                                                <span>{visible}</span>
                                            </button>
                                        }
                                    });
                                    if collapsible {
                                        view! {
                                            <details
                                                id=card_id
                                                class="af-v2-card mh-guide-card mh-guide-card--collapsible"
                                                open=idx == 0
                                                tabindex="-1"
                                            >
                                                <summary class="mh-guide-card-summary">
                                                    <span class="mh-guide-card-icon">
                                                        <Icon name=card.icon />
                                                    </span>
                                                    <div class="mh-guide-card-copy">
                                                        <span class="mh-guide-card-title">{card.name}</span>
                                                        <span class="af-v2-hint">{card.subtitle}</span>
                                                    </div>
                                                    <span class="mh-guide-card-chevron" aria-hidden="true">
                                                        <Icon name=IconName::ChevronDown class="af-icon--sm" />
                                                    </span>
                                                </summary>
                                                <div class="mh-guide-card-body">
                                                    <ol class="mh-guide-steps">
                                                        {render_step(s0, is_web)}
                                                        {render_step(s1, is_web)}
                                                        {render_step(s2, is_web)}
                                                    </ol>
                                                    {connect_btn.map(|btn| view! {
                                                        <div class="mh-guide-card-actions">{btn}</div>
                                                    })}
                                                    <p class="mh-guide-tip">{card.tip}</p>
                                                </div>
                                            </details>
                                        }
                                        .into_any()
                                    } else {
                                        view! {
                                            <article id=card_id class="af-v2-card mh-guide-card" tabindex="-1">
                                                <div class="mh-guide-card-head">
                                                    <span class="mh-guide-card-icon">
                                                        <Icon name=card.icon />
                                                    </span>
                                                    <div class="mh-guide-card-copy">
                                                        <h3 class="mh-guide-card-title">{card.name}</h3>
                                                        <span class="af-v2-hint">{card.subtitle}</span>
                                                    </div>
                                                    {connect_btn}
                                                </div>
                                                <ol class="mh-guide-steps">
                                                    {render_step(s0, is_web)}
                                                    {render_step(s1, is_web)}
                                                    {render_step(s2, is_web)}
                                                </ol>
                                                <p class="mh-guide-tip">{card.tip}</p>
                                            </article>
                                        }
                                        .into_any()
                                    }
                                })
                                .collect_view()}
                        </div>
                    }
                }}
            </section>

            <section class="af-v2-panel af-v2-panel--pad mh-guide-pwa">
                <div class="af-v2-section-head">
                    <h2 class="af-v2-section-title">"Add McHub to your phone"</h2>
                    <button
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        data-variant="ghost"
                        on:click=move |_| ctx.navigate("/issues?new=1")
                    >
                        <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                        <span>"Report a problem"</span>
                    </button>
                </div>
                <div class="mh-guide-pwa-grid">
                    <div class="mh-guide-pwa-row">
                        <Icon name=IconName::Smartphone class="af-icon--sm" />
                        <div>
                            <strong>"iPhone & iPad (Safari): "</strong>
                            <span>"Tap Share → Add to Home Screen for quick full-screen access to Connect a TV and Help & Fixes."</span>
                        </div>
                    </div>
                    <div class="mh-guide-pwa-row">
                        <Icon name=IconName::Download class="af-icon--sm" />
                        <div>
                            <strong>"Android (Chrome): "</strong>
                            <span>"Tap the browser menu → Install app (or Add to Home screen) to keep McHub on your home screen."</span>
                        </div>
                    </div>
                </div>
            </section>
        </section>
    }
}

/// Minimal ISO/IEC 18004 byte-mode QR encoder (Versions 1–6, EC Level L) returning
/// `(viewbox_size, svg_path_d)` with a 2-module quiet zone and zero inline styles.
mod qr {
    struct VersionSpec {
        version: usize,
        size: usize,
        blocks: usize,
        data_per_block: usize,
        ec_per_block: usize,
        align: &'static [usize],
    }

    const SPECS: [VersionSpec; 6] = [
        VersionSpec {
            version: 1,
            size: 21,
            blocks: 1,
            data_per_block: 19,
            ec_per_block: 7,
            align: &[],
        },
        VersionSpec {
            version: 2,
            size: 25,
            blocks: 1,
            data_per_block: 34,
            ec_per_block: 10,
            align: &[6, 18],
        },
        VersionSpec {
            version: 3,
            size: 29,
            blocks: 1,
            data_per_block: 55,
            ec_per_block: 15,
            align: &[6, 22],
        },
        VersionSpec {
            version: 4,
            size: 33,
            blocks: 1,
            data_per_block: 80,
            ec_per_block: 20,
            align: &[6, 26],
        },
        VersionSpec {
            version: 5,
            size: 37,
            blocks: 1,
            data_per_block: 108,
            ec_per_block: 26,
            align: &[6, 30],
        },
        VersionSpec {
            version: 6,
            size: 41,
            blocks: 2,
            data_per_block: 68,
            ec_per_block: 18,
            align: &[6, 34],
        },
    ];

    fn gf_mul(mut a: u8, mut b: u8) -> u8 {
        let mut p = 0u8;
        for _ in 0..8 {
            if b & 1 != 0 {
                p ^= a;
            }
            let hi = a & 0x80;
            a <<= 1;
            if hi != 0 {
                a ^= 0x1d;
            }
            b >>= 1;
        }
        p
    }

    fn rs_encode(data: &[u8], ec_len: usize) -> Vec<u8> {
        let mut gen = vec![1u8];
        let mut root = 1u8;
        for _ in 0..ec_len {
            let mut next = vec![0u8; gen.len() + 1];
            for (i, &c) in gen.iter().enumerate() {
                next[i] ^= c;
                next[i + 1] ^= gf_mul(c, root);
            }
            gen = next;
            root = gf_mul(root, 2);
        }
        let mut rem = vec![0u8; ec_len];
        for &byte in data {
            let factor = byte ^ rem[0];
            rem.remove(0);
            rem.push(0);
            if factor != 0 {
                for i in 0..ec_len {
                    rem[i] ^= gf_mul(gen[i + 1], factor);
                }
            }
        }
        rem
    }

    fn format_bits_l(mask: u8) -> u16 {
        let data = (0b01u16 << 3) | u16::from(mask & 7);
        let mut rem = data << 10;
        for i in (10..=14).rev() {
            if (rem >> i) & 1 != 0 {
                rem ^= 0x537 << (i - 10);
            }
        }
        ((data << 10) | rem) ^ 0x5412
    }

    fn mask_bit(mask: u8, r: usize, c: usize) -> bool {
        match mask {
            0 => (r + c).is_multiple_of(2),
            1 => r.is_multiple_of(2),
            2 => c.is_multiple_of(3),
            3 => (r + c).is_multiple_of(3),
            4 => ((r / 2) + (c / 3)).is_multiple_of(2),
            5 => ((r * c) % 2) + ((r * c) % 3) == 0,
            6 => (((r * c) % 2) + ((r * c) % 3)).is_multiple_of(2),
            _ => (((r + c) % 2) + ((r * c) % 3)).is_multiple_of(2),
        }
    }

    pub fn encode_matrix(text: &str) -> Option<(usize, Vec<bool>)> {
        let bytes = text.as_bytes();
        let spec = SPECS
            .iter()
            .find(|s| bytes.len() + 2 <= s.blocks * s.data_per_block)?;
        let total_data = spec.blocks * spec.data_per_block;

        // Byte mode bitstream: 0100 + 8-bit length + bytes + terminator + pad bytes.
        let mut bits: Vec<bool> = Vec::with_capacity(total_data * 8);
        let push_bits = |bits: &mut Vec<bool>, val: u32, len: usize| {
            for i in (0..len).rev() {
                bits.push(((val >> i) & 1) != 0);
            }
        };
        push_bits(&mut bits, 0b0100, 4);
        push_bits(&mut bits, bytes.len() as u32, 8);
        for &b in bytes {
            push_bits(&mut bits, u32::from(b), 8);
        }
        let max_bits = total_data * 8;
        let term = (max_bits - bits.len()).min(4);
        push_bits(&mut bits, 0, term);
        while !bits.len().is_multiple_of(8) {
            bits.push(false);
        }
        let mut codewords = Vec::with_capacity(total_data);
        for chunk in bits.as_chunks::<8>().0 {
            let mut b = 0u8;
            for &bit in chunk {
                b = (b << 1) | u8::from(bit);
            }
            codewords.push(b);
        }
        let mut pad_idx = 0usize;
        while codewords.len() < total_data {
            codewords.push(if pad_idx.is_multiple_of(2) {
                0xEC
            } else {
                0x11
            });
            pad_idx += 1;
        }

        // Split into RS blocks and interleave.
        let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(spec.blocks);
        let mut ec_blocks: Vec<Vec<u8>> = Vec::with_capacity(spec.blocks);
        for b in 0..spec.blocks {
            let start = b * spec.data_per_block;
            let slice = &codewords[start..start + spec.data_per_block];
            data_blocks.push(slice);
            ec_blocks.push(rs_encode(slice, spec.ec_per_block));
        }
        let mut stream = Vec::with_capacity(total_data + spec.blocks * spec.ec_per_block);
        for i in 0..spec.data_per_block {
            for blk in &data_blocks {
                stream.push(blk[i]);
            }
        }
        for i in 0..spec.ec_per_block {
            for blk in &ec_blocks {
                stream.push(blk[i]);
            }
        }

        let n = spec.size;
        let mut is_fn = vec![false; n * n];
        let mut base = vec![false; n * n];

        let set_fn = |base: &mut [bool], is_fn: &mut [bool], r: usize, c: usize, dark: bool| {
            base[r * n + c] = dark;
            is_fn[r * n + c] = true;
        };

        // Finder patterns + separators.
        for &(fr, fc) in &[(0isize, 0isize), (0, n as isize - 7), (n as isize - 7, 0)] {
            for dr in -1isize..=7 {
                for dc in -1isize..=7 {
                    let rr = fr + dr;
                    let cc = fc + dc;
                    if rr < 0 || cc < 0 || rr >= n as isize || cc >= n as isize {
                        continue;
                    }
                    let dark = (0..=6).contains(&dr)
                        && (0..=6).contains(&dc)
                        && (dr == 0
                            || dr == 6
                            || dc == 0
                            || dc == 6
                            || ((2..=4).contains(&dr) && (2..=4).contains(&dc)));
                    set_fn(&mut base, &mut is_fn, rr as usize, cc as usize, dark);
                }
            }
        }

        // Timing patterns.
        for i in 8..(n - 8) {
            let dark = i.is_multiple_of(2);
            set_fn(&mut base, &mut is_fn, 6, i, dark);
            set_fn(&mut base, &mut is_fn, i, 6, dark);
        }

        // Alignment patterns.
        for &ar in spec.align {
            for &ac in spec.align {
                // Finder patterns sit in the top-left, top-right and bottom-left corners.
                let (top, bottom) = (ar <= 8, ar >= n - 9);
                let (left, right) = (ac <= 8, ac >= n - 9);
                let overlaps_finder = (top && (left || right)) || (bottom && left);
                if overlaps_finder {
                    continue;
                }
                for dr in -2isize..=2 {
                    for dc in -2isize..=2 {
                        let dark = dr.abs().max(dc.abs()) != 1;
                        set_fn(
                            &mut base,
                            &mut is_fn,
                            (ar as isize + dr) as usize,
                            (ac as isize + dc) as usize,
                            dark,
                        );
                    }
                }
            }
        }

        // Reserve format info cells & dark module.
        for i in 0..=8 {
            if i != 6 {
                is_fn[8 * n + i] = true;
                is_fn[i * n + 8] = true;
            }
        }
        for i in (n - 8)..n {
            is_fn[8 * n + i] = true;
        }
        for i in (n - 7)..n {
            is_fn[i * n + 8] = true;
        }
        set_fn(&mut base, &mut is_fn, 4 * spec.version + 9, 8, true);

        // Place data bits in zigzag column pairs.
        let mut bit_idx = 0usize;
        let total_stream_bits = stream.len() * 8;
        let mut col = n as isize - 1;
        let mut upward = true;
        while col > 0 {
            if col == 6 {
                col -= 1;
            }
            for step in 0..n {
                let r = if upward { n - 1 - step } else { step };
                for dc in 0..2 {
                    let c = (col - dc) as usize;
                    if !is_fn[r * n + c] {
                        let dark = if bit_idx < total_stream_bits {
                            let byte = stream[bit_idx / 8];
                            let bit = 7 - (bit_idx % 8);
                            bit_idx += 1;
                            ((byte >> bit) & 1) != 0
                        } else {
                            false
                        };
                        base[r * n + c] = dark;
                    }
                }
            }
            upward = !upward;
            col -= 2;
        }

        // Evaluate all 8 masks with run-length & balance penalty, pick lowest.
        let mut best_grid = Vec::new();
        let mut best_score = usize::MAX;
        for mask in 0u8..8 {
            let mut grid = base.clone();
            for r in 0..n {
                for c in 0..n {
                    if !is_fn[r * n + c] && mask_bit(mask, r, c) {
                        grid[r * n + c] = !grid[r * n + c];
                    }
                }
            }
            let fmt = format_bits_l(mask);
            let fbit = |idx: u32| ((fmt >> idx) & 1) != 0;
            let copy1: [(usize, usize); 15] = [
                (8, 0),
                (8, 1),
                (8, 2),
                (8, 3),
                (8, 4),
                (8, 5),
                (8, 7),
                (8, 8),
                (7, 8),
                (5, 8),
                (4, 8),
                (3, 8),
                (2, 8),
                (1, 8),
                (0, 8),
            ];
            for (i, &(r, c)) in copy1.iter().enumerate() {
                grid[r * n + c] = fbit(14 - i as u32);
            }
            for i in 0..7 {
                grid[(n - 1 - i) * n + 8] = fbit(14 - i as u32);
            }
            for i in 0..8 {
                grid[8 * n + (n - 8 + i)] = fbit(7 - i as u32);
            }

            let score = penalty_score(&grid, n);
            if score < best_score {
                best_score = score;
                best_grid = grid;
            }
        }

        Some((n, best_grid))
    }

    fn penalty_score(grid: &[bool], n: usize) -> usize {
        let mut score = 0usize;
        // Horizontal and vertical runs >= 5.
        for r in 0..n {
            let mut run = 1usize;
            for c in 1..n {
                if grid[r * n + c] == grid[r * n + c - 1] {
                    run += 1;
                } else {
                    if run >= 5 {
                        score += run - 2;
                    }
                    run = 1;
                }
            }
            if run >= 5 {
                score += run - 2;
            }
        }
        for c in 0..n {
            let mut run = 1usize;
            for r in 1..n {
                if grid[r * n + c] == grid[(r - 1) * n + c] {
                    run += 1;
                } else {
                    if run >= 5 {
                        score += run - 2;
                    }
                    run = 1;
                }
            }
            if run >= 5 {
                score += run - 2;
            }
        }
        // 2x2 same-color blocks.
        for r in 0..(n - 1) {
            for c in 0..(n - 1) {
                let v = grid[r * n + c];
                if grid[r * n + c + 1] == v
                    && grid[(r + 1) * n + c] == v
                    && grid[(r + 1) * n + c + 1] == v
                {
                    score += 3;
                }
            }
        }
        // Dark/light balance.
        let dark = grid.iter().filter(|&&b| b).count();
        let pct = (dark * 100) / (n * n);
        score += (pct.abs_diff(50) / 5) * 10;
        score
    }

    pub fn encode_svg(text: &str) -> Option<(usize, String)> {
        let (n, grid) = encode_matrix(text)?;
        let quiet = 2usize;
        let vb = n + quiet * 2;
        let mut d = String::with_capacity(n * n * 4);
        for r in 0..n {
            let mut c = 0usize;
            while c < n {
                if !grid[r * n + c] {
                    c += 1;
                    continue;
                }
                let start = c;
                while c < n && grid[r * n + c] {
                    c += 1;
                }
                let run = c - start;
                use std::fmt::Write as _;
                let _ = write!(d, "M{} {}h{run}v1h-{run}z", start + quiet, r + quiet);
            }
        }
        Some((vb, d))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn format_bits_match_iso_18004_level_l() {
            let expected: [u16; 8] = [
                0x77C4, 0x72F3, 0x7DAA, 0x789D, 0x662F, 0x6318, 0x6C41, 0x6976,
            ];
            for (mask, &want) in expected.iter().enumerate() {
                assert_eq!(format_bits_l(mask as u8), want, "mask {mask}");
            }
        }

        #[test]
        fn encodes_typical_watch_urls() {
            let (vb, path) = encode_svg("https://watch.example.com").expect("encode url");
            assert_eq!(vb, 29); // Version 2 (25) + 4 quiet zone
            assert!(path.starts_with('M'));
            assert!(encode_svg("https://media.family.example.org:8096/web/index.html").is_some());
        }
    }
}
