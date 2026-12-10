//! Device setup & "TV & App Setup" guide with one-click watch address copy and TV code sign-in.

use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::copy_to_clipboard;
use crate::components::Chip;
use crate::icons::{Icon, IconName};

struct SetupCard {
    name: &'static str,
    subtitle: &'static str,
    icon: IconName,
    supports_qc: bool,
    is_web_browser: bool,
    steps: [&'static str; 3],
    tip: &'static str,
}

const DEVICE_CARDS: [SetupCard; 6] = [
    SetupCard {
        name: "Apple TV",
        subtitle: "Recommended app: Swiftfin or Infuse",
        icon: IconName::Tv,
        supports_qc: true,
        is_web_browser: false,
        steps: [
            "Open the App Store on your Apple TV and install Swiftfin (or Infuse).",
            "Choose Add Server and type or paste the watch address from above.",
            "Select Quick Connect on your TV, then tap Connect TV here to enter the 6-digit code.",
        ],
        tip: "Swiftfin is free and works with TV code sign-in. Infuse is another great Apple TV app if you prefer signing in with your username and password.",
    },
    SetupCard {
        name: "Roku",
        subtitle: "Roku TV · Streaming Stick · Ultra",
        icon: IconName::Cast,
        supports_qc: true,
        is_web_browser: false,
        steps: [
            "Open Streaming Channels on your Roku and search for the official Jellyfin app.",
            "Enter the watch address from above on the first setup screen.",
            "Choose Quick Connect on your TV, then tap Connect TV here to approve the 6-digit code.",
        ],
        tip: "Once connected, your Roku stays signed in so you only have to type the address once.",
    },
    SetupCard {
        name: "Amazon Fire TV",
        subtitle: "Fire TV Stick · Fire TV Cube",
        icon: IconName::Tv,
        supports_qc: true,
        is_web_browser: false,
        steps: [
            "Open the Amazon Appstore on your Fire TV and install Jellyfin for Fire TV.",
            "Enter the watch address shown at the top of this page.",
            "Pick Quick Connect on your TV, then tap Connect TV here to enter the 6-digit code from your phone.",
        ],
        tip: "If surround sound feels quiet on a soundbar, open Jellyfin Settings → Playback and switch Audio Output to Direct.",
    },
    SetupCard {
        name: "Google TV & Android TV",
        subtitle: "Chromecast · Sony / TCL / Hisense · Shield",
        icon: IconName::Monitor,
        supports_qc: true,
        is_web_browser: false,
        steps: [
            "Open the Google Play Store on your TV and install Jellyfin for Android TV.",
            "Type the full watch address shown above (including https://).",
            "Choose Quick Connect on your TV, then tap Connect TV here and enter the 6-digit code.",
        ],
        tip: "If a movie ever looks slightly choppy, turn on Refresh Rate Switching in the app's playback settings.",
    },
    SetupCard {
        name: "iPhone & iPad",
        subtitle: "Swiftfin or Jellyfin from the App Store",
        icon: IconName::Smartphone,
        supports_qc: true,
        is_web_browser: false,
        steps: [
            "Install Swiftfin (or the official Jellyfin app) from the App Store.",
            "Tap Add Server and paste the watch address you copied above.",
            "Sign in with your username and password, or use Quick Connect from another device.",
        ],
        tip: "Using Swiftfin on iPhone and iPad gives smoother playback and simpler controls for movies and shows.",
    },
    SetupCard {
        name: "Computer / Web Browser",
        subtitle: "Mac · Windows · Chromebook",
        icon: IconName::Globe,
        supports_qc: false,
        is_web_browser: true,
        steps: [
            "Copy the watch address above and paste it into Chrome, Safari, or Edge.",
            "Sign in with the same username and password you use here.",
            "Bookmark the page so you can jump straight to your shows anytime.",
        ],
        tip: "For the smoothest picture and sound on Mac or Windows, you can also install the free Jellyfin Media Player desktop app.",
    },
];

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
        let (url, _) = effective_jf_url.get_untracked();
        if url.is_empty() {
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
                        is_demo_placeholder.then(|| view! { <Chip tone="accent" small=true>"Demo address"</Chip> })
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
                    view! {
                        <div class="mh-guide-url-bar">
                            <code class="mh-guide-url-code">{url}</code>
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
                                {open_href.map(|href| {
                                    view! {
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
                                    }
                                })}
                            </div>
                        </div>
                    }
                    .into_any()
                }}
            </section>

            <section class="af-v2-section">
                <div class="af-v2-section-head">
                    <h2 class="af-v2-section-title">"Pick your device"</h2>
                    <span class="af-v2-section-meta">"Step-by-step setup"</span>
                </div>

                <div class="mh-guide-grid">
                    {DEVICE_CARDS
                        .into_iter()
                        .map(|card| {
                            let is_web = card.is_web_browser;
                            let step1_static = card.steps[0];
                            let step2 = card.steps[1];
                            let step3 = card.steps[2];
                            view! {
                                <article class="af-v2-card mh-guide-card">
                                    <div class="mh-guide-card-head">
                                        <span class="mh-guide-card-icon">
                                            <Icon name=card.icon />
                                        </span>
                                        <div class="mh-guide-card-copy">
                                            <h3 class="mh-guide-card-title">{card.name}</h3>
                                            <span class="af-v2-hint">{card.subtitle}</span>
                                        </div>
                                        {card.supports_qc.then(|| {
                                            view! {
                                                <button
                                                    type="button"
                                                    class="af-v2-btn af-v2-btn--xs"
                                                    data-tone="accent"
                                                    on:click=move |_| ctx.quick_connect_open.set(true)
                                                >
                                                    "Connect TV"
                                                </button>
                                            }
                                        })}
                                    </div>
                                    <ol class="mh-guide-steps">
                                        <li>
                                            {move || {
                                                if is_web {
                                                    let (url, is_demo) = effective_jf_url.get();
                                                    if !url.is_empty() && !is_demo {
                                                        "Click “Open in browser” above, or paste the watch address into Chrome, Safari, or Edge."
                                                    } else if !url.is_empty() {
                                                        "Copy the watch address above and paste it into Chrome, Safari, or Edge."
                                                    } else {
                                                        "Ask your host for the watch address, then open it in Chrome, Safari, or Edge."
                                                    }
                                                } else {
                                                    step1_static
                                                }
                                            }}
                                        </li>
                                        <li>{step2}</li>
                                        <li>{step3}</li>
                                    </ol>
                                    <p class="mh-guide-tip">{card.tip}</p>
                                </article>
                            }
                        })
                        .collect_view()}
                </div>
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
