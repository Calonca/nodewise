use nsh_platform_linux as platform;

// contract main
//   note    starts the GTK platform with App (title Calculator, app id dev.ontology.calculator);
//   note    not checked: it opens a window. tools/headless.sh runs it in a private compositor
fn main() -> impl std::process::Termination {
    env_logger::init();
    platform::run_app(
        platform::AppSource::Rust(platform::Root::of::<calc_app::App>()),
        platform::AppOptions {
            title: "Calculator".to_owned(),
            app_id: "dev.ontology.calculator".to_owned(),
            ..Default::default()
        },
    )
}
