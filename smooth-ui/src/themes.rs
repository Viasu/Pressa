#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColorMode {
    #[default]
    System,
    Light,
    Dark,
    HighContrast,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ListDensity {
    Compact,
    #[default]
    Standard,
    Comfortable,
}

impl ListDensity {
    pub const ALL: [Self; 3] = [Self::Compact, Self::Standard, Self::Comfortable];

    pub fn row_height(self) -> f32 {
        match self {
            Self::Compact => 24.0,
            Self::Standard => 30.0,
            Self::Comfortable => 36.0,
        }
    }

    pub fn font_size(self) -> f32 {
        match self {
            Self::Compact => 12.0,
            Self::Standard => 13.0,
            Self::Comfortable => 14.0,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::Compact => crate::language::tr("紧凑"),
            Self::Standard => crate::language::tr("标准"),
            Self::Comfortable => crate::language::tr("舒适"),
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::Compact => "compact",
            Self::Standard => "standard",
            Self::Comfortable => "comfortable",
        }
    }

    pub fn from_code(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "compact" => Self::Compact,
            "comfortable" => Self::Comfortable,
            _ => Self::Standard,
        }
    }
}
/// Reads the Windows DWM colorization color without changing system settings.
#[cfg(windows)]
pub fn system_accent_color() -> Option<[u8; 3]> {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmGetColorizationColor(colorization: *mut u32, opaque_blend: *mut i32) -> i32;
    }
    let mut color = 0u32;
    let mut opaque = 0i32;
    // DWM returns an ARGB value; the alpha/blending setting does not affect
    // our opaque application color.
    let hr = unsafe { DwmGetColorizationColor(&mut color, &mut opaque) };
    (hr >= 0).then_some([(color >> 16) as u8, (color >> 8) as u8, color as u8])
}

#[cfg(not(windows))]
pub fn system_accent_color() -> Option<[u8; 3]> {
    None
}
/// Detects whether Windows High Contrast mode is currently enabled.
#[cfg(windows)]
pub fn is_windows_high_contrast() -> bool {
    #[repr(C)]
    struct HighContrastW {
        cb_size: u32,
        dw_flags: u32,
        lpsz_default_scheme: *mut u16,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn SystemParametersInfoW(
            ui_action: u32,
            ui_param: u32,
            pv_param: *mut std::ffi::c_void,
            f_win_ini: u32,
        ) -> i32;
    }
    const SPI_GETHIGHCONTRAST: u32 = 0x0042;
    const HCF_HIGHCONTRASTON: u32 = 0x0000_0001;
    let mut hc = HighContrastW {
        cb_size: std::mem::size_of::<HighContrastW>() as u32,
        dw_flags: 0,
        lpsz_default_scheme: std::ptr::null_mut(),
    };
    // SAFETY: `hc` is initialized with the exact struct size and lives for the call.
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            hc.cb_size,
            (&mut hc as *mut HighContrastW).cast(),
            0,
        )
    };
    ok != 0 && (hc.dw_flags & HCF_HIGHCONTRASTON) != 0
}

#[cfg(not(windows))]
pub fn is_windows_high_contrast() -> bool {
    false
}

impl ColorMode {
    pub const OPTIONS: [(&'static str, Self, &'static str); 4] = [
        ("跟随系统", Self::System, "system"),
        ("浅色", Self::Light, "light"),
        ("深色", Self::Dark, "dark"),
        ("高对比度", Self::HighContrast, "high_contrast"),
    ];

    pub fn code(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
            Self::HighContrast => "high_contrast",
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Self::System => crate::language::tr("跟随系统"),
            Self::Light => crate::language::tr("浅色"),
            Self::Dark => crate::language::tr("深色"),
            Self::HighContrast => crate::language::tr("高对比度"),
        }
    }

    pub fn from_code(raw: &str) -> Option<Self> {
        // Earlier profiles serialized the palette name followed by the color mode.
        let raw = raw.split_once(':').map_or(raw, |(_, mode)| mode);
        match raw.trim().to_ascii_lowercase().as_str() {
            "pine" | "prism" | "bento" | "forest" | "envelope" | "studio" | "fluent" | "system" => {
                Some(Self::System)
            }
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            "high_contrast" | "high-contrast" | "highcontrast" | "hc" => Some(Self::HighContrast),
            _ => None,
        }
    }

    /// Returns true if High Contrast palette should be used (either explicitly
    /// selected or auto-detected on Windows when `System` mode is active).
    pub fn is_high_contrast_active(self) -> bool {
        match self {
            Self::HighContrast => true,
            Self::System => is_windows_high_contrast(),
            Self::Light | Self::Dark => false,
        }
    }

    pub fn toggled(currently_dark: bool) -> Self {
        if currently_dark {
            Self::Light
        } else {
            Self::Dark
        }
    }
}

pub fn system_dark() -> bool {
    use windows::Win32::System::Registry::*;
    let mut light = 0u32;
    let mut len = 4;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            windows::core::w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut light).cast()),
            Some(&mut len),
        )
        .is_err()
            || light == 0
    }
}
