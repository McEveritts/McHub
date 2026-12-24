use leptos::prelude::*;

fn main() {
    mchub_web::crash::install_hook();
    mount_to_body(mchub_web::App);
}
