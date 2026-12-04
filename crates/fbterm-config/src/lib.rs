//! Configuration loading, saved profiles and shell discovery.

pub mod catalog;
pub mod font_features;
pub mod keys;
pub mod paths;
pub mod profile;
pub mod schemes;
pub mod settings;
pub mod settings_edit;
pub mod shells;
pub mod state;
pub mod store;

pub use paths::Paths;
pub use profile::{
    AccentStyle, AuthMethod, EnvNameProblem, LocalProfile, Profile, ProfileId, ProfileKind, Rgb,
    SshProfile, StartMode, TunnelDef, TunnelKind, env_name_problem, env_names_clash, same_env_name,
};
pub use settings::{
    MacosBlurStyle, MaxFps, SETTINGS_TEMPLATE, SecretStorage, Settings, TabBar,
    UNCOMPRESSED_DEFAULT, UNCOMPRESSED_FLOOR, WindowDecorations,
};
pub use settings_edit::SettingChange;
pub use shells::discover_shells;
pub use state::{SavedAxis, SavedLayout, SavedSplitTab, SavedState, SavedTab, SavedWindow};
pub use store::{ConfigError, MAX_JUMP_CHAIN, ProfileStore, ValidationError};
