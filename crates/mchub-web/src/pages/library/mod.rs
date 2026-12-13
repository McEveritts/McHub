//! Native Library browse (`/library/{movies,shows,collections,favorites}`) and
//! Title Detail (`/library/title/{id}`) pages.

use leptos::prelude::*;

#[component]
pub fn LibraryPage() -> impl IntoView {
    view! {
        <section class="af-v2-page mh-library-page" aria-label="Library">
            <h1 class="af-v2-page-title">"Library"</h1>
        </section>
    }
}
