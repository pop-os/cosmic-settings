// Copyright 2026 System76 <info@system76.com>
// SPDX-License-Identifier: GPL-3.0-only

use cosmic::cosmic_config::{ConfigGet, ConfigSet};
use serde::{Deserialize, Serialize};

const CLOCK: &str = "clock";
const CLOCK_SIZE: &str = "clock-size";
const CLOCK_COLOR: &str = "clock-color";

pub const WHITE: [f32; 3] = [1.0, 1.0, 1.0];

pub const COLORS: [[f32; 3]; 5] = [
    WHITE,
    [0.0, 0.0, 0.0],
    [94.0 / 255.0, 219.0 / 255.0, 140.0 / 255.0],
    [1.0, 92.0 / 255.0, 92.0 / 255.0],
    [62.0 / 255.0, 136.0 / 255.0, 1.0],
];

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum Size {
    Small,
    #[default]
    Medium,
    Large,
}

impl Size {
    pub const ALL: [Self; 3] = [Self::Small, Self::Medium, Self::Large];
}

pub struct Clock {
    pub enabled: bool,
    pub size: Size,
    pub color: [f32; 3],
}

pub fn load() -> Clock {
    match cosmic_bg_config::shared() {
        Ok(config) => Clock {
            enabled: config.get(CLOCK).unwrap_or_default(),
            size: config.get(CLOCK_SIZE).unwrap_or_default(),
            color: config.get(CLOCK_COLOR).unwrap_or(WHITE),
        },
        Err(why) => {
            tracing::error!(?why, "failed to open the background config");
            Clock {
                enabled: false,
                size: Size::default(),
                color: WHITE,
            }
        }
    }
}

pub fn set_enabled(enabled: bool) {
    set(CLOCK, enabled);
}

pub fn set_size(size: Size) {
    set(CLOCK_SIZE, size);
}

pub fn set_color(color: [f32; 3]) {
    set(CLOCK_COLOR, color);
}

fn set<T: Serialize>(key: &str, value: T) {
    match cosmic_bg_config::shared() {
        Ok(config) => {
            if let Err(why) = config.set(key, value) {
                tracing::error!(?why, key, "failed to save the wallpaper clock");
            }
        }
        Err(why) => tracing::error!(?why, "failed to open the background config"),
    }
}
