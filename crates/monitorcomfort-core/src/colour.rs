/// Red, green and blue gain values as the monitor's DDC/CI controls take them (0–100).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RgbGains {
    pub red: i32,
    pub green: i32,
    pub blue: i32,
}

impl RgbGains {
    pub const fn new(red: i32, green: i32, blue: i32) -> Self {
        Self { red, green, blue }
    }
}

/// Maps a white-point colour temperature to per-channel gain multipliers.
pub struct ColourTemperature;

impl ColourTemperature {
    pub const MINIMUM: i32 = 2000;
    pub const NEUTRAL: i32 = 6500;
    const TABLE_STEP: i32 = 500;

    // Blackbody white points in sRGB relative to 6500K, from Redshift's colorramp.c table
    // sampled every 500K. Index 0 is 2000K.
    const TABLE: [(f64, f64, f64); 10] = [
        (1.0, 0.543_600_78, 0.086_799_49),
        (1.0, 0.643_731_09, 0.288_196_79),
        (1.0, 0.719_769_51, 0.428_601_52),
        (1.0, 0.779_876_99, 0.546_422_68),
        (1.0, 0.828_547_86, 0.648_165_70),
        (1.0, 0.868_607_04, 0.736_887_97),
        (1.0, 0.901_982_30, 0.814_655_02),
        (1.0, 0.938_539_86, 0.881_304_58),
        (1.0, 0.971_074_39, 0.943_059_85),
        (1.0, 1.0, 1.0),
    ];

    /// Clamps to the supported range: this app only warms the screen, never cools it.
    pub fn clamp(kelvin: i32) -> i32 {
        kelvin.clamp(Self::MINIMUM, Self::NEUTRAL)
    }

    /// Scales each channel of a neutral gain setting to reach `kelvin`.
    pub fn gains(kelvin: i32, neutral: RgbGains) -> RgbGains {
        let (red, green, blue) = Self::multipliers(kelvin);
        RgbGains::new(
            (f64::from(neutral.red) * red).round_ties_even() as i32,
            (f64::from(neutral.green) * green).round_ties_even() as i32,
            (f64::from(neutral.blue) * blue).round_ties_even() as i32,
        )
    }

    pub fn multipliers(kelvin: i32) -> (f64, f64, f64) {
        let position = f64::from(Self::clamp(kelvin) - Self::MINIMUM) / f64::from(Self::TABLE_STEP);
        let lower = position.floor() as usize;
        if lower >= Self::TABLE.len() - 1 {
            return Self::TABLE[Self::TABLE.len() - 1];
        }

        let fraction = position - (lower as f64);
        let a = Self::TABLE[lower];
        let b = Self::TABLE[lower + 1];
        (
            a.0 + ((b.0 - a.0) * fraction),
            a.1 + ((b.1 - a.1) * fraction),
            a.2 + ((b.2 - a.2) * fraction),
        )
    }

    /// Approximate sRGB swatch colour for UI previews of a white-point temperature.
    pub fn srgb_swatch(kelvin: i32) -> (u8, u8, u8) {
        let (r, g, b) = Self::multipliers(kelvin);
        (
            (r * 255.0).round_ties_even().clamp(0.0, 255.0) as u8,
            (g * 255.0).round_ties_even().clamp(0.0, 255.0) as u8,
            (b * 255.0).round_ties_even().clamp(0.0, 255.0) as u8,
        )
    }
}
