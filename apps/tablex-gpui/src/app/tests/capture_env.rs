// Dev-only captures (`capture_*_screens`): `TABLEX_CAPTURE_SIZE=1000x700` sets the window size and `TABLEX_CAPTURE_LOCALE=vi`
// the language (`en` by default); a fresh app applies the language of its settings (English in tests), so the capture applies it again
// once the app is built, the way a language switch reaches open views.

#[cfg(feature = "bench")]
fn capture_size(default: (f32, f32)) -> gpui::Size<gpui::Pixels> {
    let (width, height) = std::env::var("TABLEX_CAPTURE_SIZE")
        .ok()
        .and_then(|size| {
            let (width, height) = size.split_once('x')?;
            Some((width.parse().ok()?, height.parse().ok()?))
        })
        .unwrap_or(default);
    gpui::size(gpui::px(width), gpui::px(height))
}

#[cfg(feature = "bench")]
fn capture_apply_locale(cx: &mut gpui::HeadlessAppContext, handle: gpui::AnyWindowHandle, app: &gpui::Entity<AppRoot>) {
    let locale = match std::env::var("TABLEX_CAPTURE_LOCALE").as_deref() {
        Ok("vi") => Some(crate::i18n::Locale::Vi),
        Ok("zh") => Some(crate::i18n::Locale::Zh),
        _ => None,
    };
    if let Some(locale) = locale {
        crate::i18n::set(locale);
        let _ = cx.update_window(handle, |_, window, app_cx| app.update(app_cx, |this, cx| this.settings_language_changed(window, cx)));
    }
}
