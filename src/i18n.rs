/// Supported UI languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    ZhCn,
    EnUs,
}

impl Lang {
    /// Detect system UI language via Win32 `GetUserDefaultUILanguage`.
    /// Defaults to English for non-Chinese locales.
    pub fn detect_system() -> Self {
        #[cfg(target_os = "windows")]
        {
            // SAFETY: Win32 `GetUserDefaultUILanguage` takes no pointers and returns a LANGID.
            let lang_id = unsafe { windows::Win32::Globalization::GetUserDefaultUILanguage() };
            let primary_lang = lang_id & 0x03FF;
            // LANG_CHINESE == 0x04
            if primary_lang == 0x04 {
                return Self::ZhCn;
            }
        }
        Self::EnUs
    }
}

/// Lightweight compile-time bilingual text catalog.
pub struct Strings {
    pub app_title: &'static str,
    pub drop_hint_title: &'static str,
    pub drop_hint_sub: &'static str,
    pub current_file_label: &'static str,
    pub loading_label: &'static str,
    pub error_title: &'static str,
    pub decode_failed_prefix: &'static str,
    pub ready_status: &'static str,
}

impl Strings {
    pub const fn for_lang(lang: Lang) -> Self {
        match lang {
            Lang::ZhCn => Self {
                app_title: "WinPic",
                drop_hint_title: "拖放图片到此处打开",
                drop_hint_sub: "支持 JPEG / PNG / WebP / GIF / BMP · 支持命令行打开",
                current_file_label: "已加载路径：",
                loading_label: "正在解码图片…",
                error_title: "无法打开图片",
                decode_failed_prefix: "无法打开图片",
                ready_status: "M1 极速画布就绪 (DX12)",
            },
            Lang::EnUs => Self {
                app_title: "WinPic",
                drop_hint_title: "Drop an image here to open",
                drop_hint_sub: "Supports JPEG / PNG / WebP / GIF / BMP · Or pass a file via CLI",
                current_file_label: "Loaded path: ",
                loading_label: "Decoding image…",
                error_title: "Unable to open image",
                decode_failed_prefix: "Unable to open image",
                ready_status: "M1 Canvas Ready (DX12)",
            },
        }
    }
}
