use i18n_embed::{
    DefaultLocalizer, LanguageLoader, Localizer,
    fluent::{FluentLanguageLoader, fluent_language_loader},
};
use rust_embed::RustEmbed;
use std::sync::LazyLock;

#[derive(RustEmbed)]
#[folder = "i18n/"]
struct Localizations;

pub static LANGUAGE_LOADER: LazyLock<FluentLanguageLoader> = LazyLock::new(|| {
    let loader: FluentLanguageLoader = fluent_language_loader!();

    loader
        .load_fallback_language(&Localizations)
        .expect("Error while loading fallback language");

    loader
});

#[macro_export]
macro_rules! fl {
    ($message_id:literal) => {{
        i18n_embed_fl::fl!($crate::localize::LANGUAGE_LOADER, $message_id)
    }};
    ($message_id:literal, $name:ident = $value:expr) => {{
        i18n_embed_fl::fl!($crate::localize::LANGUAGE_LOADER, $message_id, $name = $value)
    }};
}

fn localizer() -> Box<dyn Localizer> {
    Box::from(DefaultLocalizer::new(&*LANGUAGE_LOADER, &Localizations))
}

pub fn localize() {
    let localizer = localizer();
    let requested_languages = i18n_embed::DesktopLanguageRequester::requested_languages();

    if let Err(error) = localizer.select(&requested_languages) {
        eprintln!("Error while loading language for cosmic-power-monitor: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polish_locale_is_available_and_parses() {
        let loader: FluentLanguageLoader = fluent_language_loader!();
        let pl = "pl".parse().expect("valid language identifier");
        let selected = i18n_embed::select(&loader, &Localizations, &[pl])
            .expect("polish should be available and parse");
        assert_eq!(selected[0].to_string(), "pl");
        assert!(
            selected.iter().any(|language| language.language == "en"),
            "english fallback should be loaded after polish"
        );
    }
}
