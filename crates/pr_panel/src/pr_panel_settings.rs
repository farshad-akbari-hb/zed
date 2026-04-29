use gpui::Pixels;
use settings::RegisterSetting;
pub use settings::{DockSide, Settings};
pub use settings_content::PrListFilter;

#[derive(Debug, Clone, Copy, PartialEq, Eq, RegisterSetting)]
pub struct PrPanelSettings {
    pub button: bool,
    pub default_width: Pixels,
    pub dock: DockSide,
    pub default_filter: PrListFilter,
}

impl Settings for PrPanelSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let panel = content.pr_panel.as_ref().unwrap();
        Self {
            button: panel.button.unwrap(),
            default_width: panel.default_width.map(gpui::px).unwrap(),
            dock: panel.dock.unwrap(),
            default_filter: panel.default_filter.unwrap(),
        }
    }
}
