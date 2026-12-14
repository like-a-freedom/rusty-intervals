//! Domain modules for business logic encapsulation.
//!
//! This module follows the **Information Expert** GRASP principle by:
//! - Encapsulating domain-specific logic in dedicated modules
//! - Keeping validation, transformation, and compaction logic close to the data
//! - Providing clear boundaries between different business concerns
//!
//! # Modules
//!
//! - [`activity_analysis`]: Activity data transformations and analysis
//! - [`coach`]: Shared deterministic coaching analytics contract
//! - [`events`]: Event/calendar validation and compaction
//! - [`fitness`]: Fitness metrics and CTL/ATL/TSB analysis
//! - [`gear`]: Gear management and compaction
//! - [`resources`]: MCP resource handling
//! - [`sport_settings`]: Sport settings filtering and compaction
//! - [`wellness`]: Wellness data summarization
//! - [`workout_validator`]: Workout Builder syntax validation
//! - [`workouts`]: Workout library operations

pub mod activity_analysis;
pub mod baseline;
pub mod coach;
pub(crate) mod endurance_evidence;
pub mod events;
pub mod fitness;
pub mod gear;
#[cfg(test)]
pub(crate) mod interval_benchmark;
pub(crate) mod interval_detection;
pub(crate) mod interval_segment;
pub mod lactate;
pub mod load;
pub mod nutrition;
pub mod progress;
pub mod resources;
pub mod sport_settings;
pub mod wellness;
pub mod workout_validator;
pub mod workouts;

// Re-export commonly used constants for convenience
pub use gear::DEFAULT_FIELDS as GEAR_DEFAULT_FIELDS;
pub use sport_settings::DEFAULT_FIELDS as SPORT_SETTINGS_DEFAULT_FIELDS;
pub use wellness::DEFAULT_FIELDS as WELLNESS_DEFAULT_FIELDS;
