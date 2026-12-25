//! `/music/charts` Regional & Global Music Charts page.

use leptos::prelude::*;
use mchub_models::{MusicChartsPage, MusicSectionToken, MusicShelf, MusicShelfStyle};
use wasm_bindgen_futures::spawn_local;

use crate::api::{encode_uri_component, get_json_cancellable, RequestCanceler};
use crate::icons::{Icon, IconName};
use crate::music::components::{MusicBackLink, MusicEmptyState};
use crate::music::ui::{MusicLoading, MusicLoadingKind, MusicPageHeader};
use crate::pages::music::home::browse::{
    classify_error_message, use_browse_cache, use_online_signal, use_scroll_restoration,
    BrowseErrorView, BrowseSeeAllView, BrowseShelf, SeeAllShelfState,
};

#[component]
pub fn MusicChartsPageView(country: Option<String>) -> impl IntoView {
    let app = crate::app();
    let cache = use_browse_cache();
    let online = use_online_signal();
    let initial_code = country
        .map(|c| c.trim().to_ascii_uppercase())
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| "US".to_string());

    let selected = RwSignal::new(initial_code.clone());
    let route_key = format!("/music/charts?country={initial_code}");
    let cached = cache.get_charts_page(&initial_code);
    let data = RwSignal::new(cached.as_ref().map(|c| Ok(c.value.clone())));
    let see_all_view = RwSignal::new(cache.get_see_all(&route_key));
    let reload = RwSignal::new(0u64);
    let canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || canceler.with_value(RequestCanceler::abort));

    let ready = Signal::derive(move || data.with(|d| matches!(d, Some(Ok(_)))));
    use_scroll_restoration(cache, route_key.clone(), ready);

    Effect::new(move |_| {
        let rev = reload.get();
        let code = selected.get();
        let cur_lib_rev = cache.library_rev();
        let existing = cache.get_charts_page(&code);
        let must_fetch = rev > 0
            || existing
                .as_ref()
                .is_none_or(|c| c.needs_refresh(cur_lib_rev));

        if let Some(ref c) = existing {
            data.set(Some(Ok(c.value.clone())));
        }
        if !must_fetch {
            return;
        }
        if existing.is_none() {
            data.set(None);
        }
        let c = canceler.get_value();
        spawn_local(async move {
            let url = format!(
                "/api/hub/music/charts?country={}",
                encode_uri_component(&code)
            );
            if let Some(res) = get_json_cancellable::<MusicChartsPage>(&url, &c).await {
                match res {
                    Ok(page) => {
                        cache.put_charts_page(code.clone(), page.clone());
                        if page.country != code {
                            cache.put_charts_page(page.country.clone(), page.clone());
                        }
                        let _ = data.try_set(Some(Ok(page)));
                    }
                    Err(err) => {
                        if data
                            .try_with_untracked(|d| !matches!(d, Some(Ok(_))))
                            .unwrap_or(false)
                        {
                            let msg = classify_error_message(
                                &err,
                                online.try_get_untracked().unwrap_or(true),
                            );
                            let _ = data.try_set(Some(Err(msg)));
                        }
                    }
                }
            }
        });
    });

    let switch_country = move |code: String| {
        let upper = code.trim().to_ascii_uppercase();
        if upper.is_empty() {
            return;
        }
        selected.set(upper.clone());
        app.replace_path(&format!(
            "/music/charts?country={}",
            encode_uri_component(&upper)
        ));
    };

    let open_see_all = Callback::new({
        let rk = route_key.clone();
        move |(shelf, _): (MusicShelf, Option<MusicSectionToken>)| {
            let st = SeeAllShelfState {
                title: shelf.title.clone(),
                shelf,
            };
            cache.set_see_all(rk.clone(), Some(st.clone()));
            see_all_view.set(Some(st));
        }
    });

    let close_see_all = Callback::new({
        let rk = route_key.clone();
        move |_| {
            cache.set_see_all(rk.clone(), None);
            see_all_view.set(None);
        }
    });

    view! {
        {move || {
            if let Some(sa) = see_all_view.get() {
                let is_ranked = sa.shelf.style == MusicShelfStyle::SongRows;
                return view! {
                    <BrowseSeeAllView
                        back_label="Charts"
                        title=sa.title
                        shelf=sa.shelf
                        ranked=is_ranked
                        on_back=close_see_all
                    />
                }.into_any();
            }

            let rk = route_key.clone();
            view! {
                <section class="mu-section mu-br-charts">
                    <MusicBackLink fallback_href="/music/new" label="New" />
                    <MusicPageHeader title="Charts">
                        {move || {
                            let (countries, current) = data.with(|d| {
                                d.as_ref()
                                    .and_then(|r| r.as_ref().ok())
                                    .map(|p| (p.countries.clone(), p.country.clone()))
                            })?;
                            (!countries.is_empty()).then(|| view! {
                                <label class="mu-br-region-select-wrap">
                                    <Icon name=IconName::Globe class="af-icon--sm" />
                                    <select
                                        class="mu-br-region-select"
                                        aria-label="Choose chart region"
                                        prop:value=current.clone()
                                        on:change=move |ev| switch_country(event_target_value(&ev))
                                    >
                                        {countries
                                            .into_iter()
                                            .map(|c| {
                                                let selected = c.code == current;
                                                view! {
                                                    <option value=c.code selected=selected>
                                                        {c.name}
                                                    </option>
                                                }
                                            })
                                            .collect_view()}
                                    </select>
                                    <Icon name=IconName::ChevronDown class="af-icon--sm mu-br-region-chevron" />
                                </label>
                            })
                        }}
                    </MusicPageHeader>

                    {move || match data.get() {
                        None => view! { <MusicLoading kind=MusicLoadingKind::Listed /> }.into_any(),
                        Some(Err(msg)) => view! {
                            <BrowseErrorView
                                message=msg
                                online=online
                                on_retry=Callback::new(move |_| reload.update(|v| *v += 1))
                            />
                        }.into_any(),
                        Some(Ok(page)) if page.shelves.is_empty() => view! {
                            <MusicEmptyState
                                icon=IconName::BarChart2
                                title="No charts for this country"
                                hint="Pick Global or another country."
                            />
                        }.into_any(),
                        Some(Ok(page)) => {
                            let rk_inner = rk.clone();
                            page.shelves
                                .into_iter()
                                .map(|shelf| {
                                    let is_ranked = shelf.style == MusicShelfStyle::SongRows;
                                    view! {
                                        <BrowseShelf
                                            shelf=shelf
                                            route_key=rk_inner.clone()
                                            ranked=is_ranked
                                            on_see_all=open_see_all
                                        />
                                    }
                                })
                                .collect_view()
                                .into_any()
                        }
                    }}
                </section>
            }.into_any()
        }}
    }
}
