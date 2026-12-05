//! Raw FFI bindings to libghostty's C embedding API.
//!
//! These bindings mirror the types and functions declared in ghostty.h.
//! Only the subset needed by limux is included.

#![allow(non_camel_case_types, non_upper_case_globals)]

use std::os::raw::{c_char, c_int, c_void};

// -------------------------------------------------------------------
// Opaque handles
// -------------------------------------------------------------------

pub type ghostty_app_t = *mut c_void;
pub type ghostty_config_t = *mut c_void;
pub type ghostty_surface_t = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_string_s {
    pub ptr: *const c_char,
    pub len: usize,
    pub sentinel: bool,
}

// -------------------------------------------------------------------
// Enums
// -------------------------------------------------------------------

pub const GHOSTTY_PLATFORM_INVALID: c_int = 0;
pub const GHOSTTY_PLATFORM_MACOS: c_int = 1;
pub const GHOSTTY_PLATFORM_IOS: c_int = 2;
pub const GHOSTTY_PLATFORM_OPENGL: c_int = 3;
pub const GHOSTTY_PLATFORM_METAL_EXTERNAL: c_int = 4;
pub const GHOSTTY_PLATFORM_METAL_EXTERNAL_LEASED: c_int = 5;
pub const GHOSTTY_PLATFORM_OFFSCREEN: c_int = 6;
pub const GHOSTTY_PLATFORM_LINUX: c_int = 7;

pub const GHOSTTY_CLIPBOARD_STANDARD: c_int = 0;
pub const GHOSTTY_CLIPBOARD_SELECTION: c_int = 1;
// Not in ghostty.h: an OSC 52 write to `p` passes apprt.Clipboard.primary.
pub const GHOSTTY_CLIPBOARD_PRIMARY: c_int = 2;

pub const GHOSTTY_CLIPBOARD_REQUEST_PASTE: c_int = 0;
pub const GHOSTTY_CLIPBOARD_REQUEST_OSC_52_READ: c_int = 1;
pub const GHOSTTY_CLIPBOARD_REQUEST_OSC_52_WRITE: c_int = 2;

pub const GHOSTTY_MOUSE_RELEASE: c_int = 0;
pub const GHOSTTY_MOUSE_PRESS: c_int = 1;

pub const GHOSTTY_MOUSE_UNKNOWN: c_int = 0;
pub const GHOSTTY_MOUSE_LEFT: c_int = 1;
pub const GHOSTTY_MOUSE_RIGHT: c_int = 2;
pub const GHOSTTY_MOUSE_MIDDLE: c_int = 3;

pub const GHOSTTY_ACTION_RELEASE: c_int = 0;
pub const GHOSTTY_ACTION_PRESS: c_int = 1;
pub const GHOSTTY_ACTION_REPEAT: c_int = 2;

pub const GHOSTTY_MODS_NONE: c_int = 0;
pub const GHOSTTY_MODS_SHIFT: c_int = 1 << 0;
pub const GHOSTTY_MODS_CTRL: c_int = 1 << 1;
pub const GHOSTTY_MODS_ALT: c_int = 1 << 2;
pub const GHOSTTY_MODS_SUPER: c_int = 1 << 3;

pub const GHOSTTY_SURFACE_CONTEXT_WINDOW: c_int = 0;
pub const GHOSTTY_SURFACE_CONTEXT_TAB: c_int = 1;
pub const GHOSTTY_SURFACE_CONTEXT_SPLIT: c_int = 2;

pub const GHOSTTY_POINT_ACTIVE: c_int = 0;
pub const GHOSTTY_POINT_VIEWPORT: c_int = 1;
pub const GHOSTTY_POINT_SCREEN: c_int = 2;
pub const GHOSTTY_POINT_SURFACE: c_int = 3;

pub const GHOSTTY_POINT_COORD_EXACT: c_int = 0;
pub const GHOSTTY_POINT_COORD_TOP_LEFT: c_int = 1;
pub const GHOSTTY_POINT_COORD_BOTTOM_RIGHT: c_int = 2;

pub const GHOSTTY_COLOR_SCHEME_LIGHT: c_int = 0;
pub const GHOSTTY_COLOR_SCHEME_DARK: c_int = 1;

// Action tags — values must match ghostty_action_tag_e in ghostty.h
pub const GHOSTTY_ACTION_QUIT: c_int = 0;
pub const GHOSTTY_ACTION_NEW_WINDOW: c_int = 1;
pub const GHOSTTY_ACTION_NEW_TAB: c_int = 2;
pub const GHOSTTY_ACTION_CLOSE_TAB: c_int = 3;
pub const GHOSTTY_ACTION_NEW_SPLIT: c_int = 4;
pub const GHOSTTY_ACTION_SCROLLBAR: c_int = 26;
pub const GHOSTTY_ACTION_RENDER: c_int = 27;
pub const GHOSTTY_ACTION_DESKTOP_NOTIFICATION: c_int = 31;
pub const GHOSTTY_ACTION_SET_TITLE: c_int = 32;
pub const GHOSTTY_ACTION_PWD: c_int = 35;
pub const GHOSTTY_ACTION_MOUSE_SHAPE: c_int = 36;
pub const GHOSTTY_ACTION_MOUSE_VISIBILITY: c_int = 37;
pub const GHOSTTY_ACTION_MOUSE_OVER_LINK: c_int = 38;
pub const GHOSTTY_ACTION_COLOR_CHANGE: c_int = 46;
pub const GHOSTTY_ACTION_RELOAD_CONFIG: c_int = 47;
pub const GHOSTTY_ACTION_CONFIG_CHANGE: c_int = 48;
pub const GHOSTTY_ACTION_CLOSE_WINDOW: c_int = 49;
pub const GHOSTTY_ACTION_RING_BELL: c_int = 50;
pub const GHOSTTY_ACTION_OPEN_URL: c_int = 54;
pub const GHOSTTY_ACTION_SHOW_CHILD_EXITED: c_int = 55;
pub const GHOSTTY_ACTION_PROGRAM_STATUS: c_int = 66;

pub type ghostty_action_mouse_shape_e = c_int;

pub const GHOSTTY_MOUSE_SHAPE_DEFAULT: ghostty_action_mouse_shape_e = 0;
pub const GHOSTTY_MOUSE_SHAPE_CONTEXT_MENU: ghostty_action_mouse_shape_e = 1;
pub const GHOSTTY_MOUSE_SHAPE_HELP: ghostty_action_mouse_shape_e = 2;
pub const GHOSTTY_MOUSE_SHAPE_POINTER: ghostty_action_mouse_shape_e = 3;
pub const GHOSTTY_MOUSE_SHAPE_PROGRESS: ghostty_action_mouse_shape_e = 4;
pub const GHOSTTY_MOUSE_SHAPE_WAIT: ghostty_action_mouse_shape_e = 5;
pub const GHOSTTY_MOUSE_SHAPE_CELL: ghostty_action_mouse_shape_e = 6;
pub const GHOSTTY_MOUSE_SHAPE_CROSSHAIR: ghostty_action_mouse_shape_e = 7;
pub const GHOSTTY_MOUSE_SHAPE_TEXT: ghostty_action_mouse_shape_e = 8;
pub const GHOSTTY_MOUSE_SHAPE_VERTICAL_TEXT: ghostty_action_mouse_shape_e = 9;
pub const GHOSTTY_MOUSE_SHAPE_ALIAS: ghostty_action_mouse_shape_e = 10;
pub const GHOSTTY_MOUSE_SHAPE_COPY: ghostty_action_mouse_shape_e = 11;
pub const GHOSTTY_MOUSE_SHAPE_MOVE: ghostty_action_mouse_shape_e = 12;
pub const GHOSTTY_MOUSE_SHAPE_NO_DROP: ghostty_action_mouse_shape_e = 13;
pub const GHOSTTY_MOUSE_SHAPE_NOT_ALLOWED: ghostty_action_mouse_shape_e = 14;
pub const GHOSTTY_MOUSE_SHAPE_GRAB: ghostty_action_mouse_shape_e = 15;
pub const GHOSTTY_MOUSE_SHAPE_GRABBING: ghostty_action_mouse_shape_e = 16;
pub const GHOSTTY_MOUSE_SHAPE_ALL_SCROLL: ghostty_action_mouse_shape_e = 17;
pub const GHOSTTY_MOUSE_SHAPE_COL_RESIZE: ghostty_action_mouse_shape_e = 18;
pub const GHOSTTY_MOUSE_SHAPE_ROW_RESIZE: ghostty_action_mouse_shape_e = 19;
pub const GHOSTTY_MOUSE_SHAPE_N_RESIZE: ghostty_action_mouse_shape_e = 20;
pub const GHOSTTY_MOUSE_SHAPE_E_RESIZE: ghostty_action_mouse_shape_e = 21;
pub const GHOSTTY_MOUSE_SHAPE_S_RESIZE: ghostty_action_mouse_shape_e = 22;
pub const GHOSTTY_MOUSE_SHAPE_W_RESIZE: ghostty_action_mouse_shape_e = 23;
pub const GHOSTTY_MOUSE_SHAPE_NE_RESIZE: ghostty_action_mouse_shape_e = 24;
pub const GHOSTTY_MOUSE_SHAPE_NW_RESIZE: ghostty_action_mouse_shape_e = 25;
pub const GHOSTTY_MOUSE_SHAPE_SE_RESIZE: ghostty_action_mouse_shape_e = 26;
pub const GHOSTTY_MOUSE_SHAPE_SW_RESIZE: ghostty_action_mouse_shape_e = 27;
pub const GHOSTTY_MOUSE_SHAPE_EW_RESIZE: ghostty_action_mouse_shape_e = 28;
pub const GHOSTTY_MOUSE_SHAPE_NS_RESIZE: ghostty_action_mouse_shape_e = 29;
pub const GHOSTTY_MOUSE_SHAPE_NESW_RESIZE: ghostty_action_mouse_shape_e = 30;
pub const GHOSTTY_MOUSE_SHAPE_NWSE_RESIZE: ghostty_action_mouse_shape_e = 31;
pub const GHOSTTY_MOUSE_SHAPE_ZOOM_IN: ghostty_action_mouse_shape_e = 32;
pub const GHOSTTY_MOUSE_SHAPE_ZOOM_OUT: ghostty_action_mouse_shape_e = 33;

pub type ghostty_action_mouse_visibility_e = c_int;

pub const GHOSTTY_MOUSE_VISIBLE: ghostty_action_mouse_visibility_e = 0;
pub const GHOSTTY_MOUSE_HIDDEN: ghostty_action_mouse_visibility_e = 1;

// Key codes (W3C UIEvents, subset)
pub const GHOSTTY_KEY_UNIDENTIFIED: c_int = 0;
// Writing System Keys
pub const GHOSTTY_KEY_BACKQUOTE: c_int = 1;
pub const GHOSTTY_KEY_BACKSLASH: c_int = 2;
pub const GHOSTTY_KEY_BRACKET_LEFT: c_int = 3;
pub const GHOSTTY_KEY_BRACKET_RIGHT: c_int = 4;
pub const GHOSTTY_KEY_COMMA: c_int = 5;
pub const GHOSTTY_KEY_DIGIT_0: c_int = 6;
pub const GHOSTTY_KEY_DIGIT_1: c_int = 7;
pub const GHOSTTY_KEY_DIGIT_2: c_int = 8;
pub const GHOSTTY_KEY_DIGIT_3: c_int = 9;
pub const GHOSTTY_KEY_DIGIT_4: c_int = 10;
pub const GHOSTTY_KEY_DIGIT_5: c_int = 11;
pub const GHOSTTY_KEY_DIGIT_6: c_int = 12;
pub const GHOSTTY_KEY_DIGIT_7: c_int = 13;
pub const GHOSTTY_KEY_DIGIT_8: c_int = 14;
pub const GHOSTTY_KEY_DIGIT_9: c_int = 15;
pub const GHOSTTY_KEY_EQUAL: c_int = 16;
pub const GHOSTTY_KEY_INTL_BACKSLASH: c_int = 17;
pub const GHOSTTY_KEY_INTL_RO: c_int = 18;
pub const GHOSTTY_KEY_INTL_YEN: c_int = 19;
pub const GHOSTTY_KEY_A: c_int = 20;
pub const GHOSTTY_KEY_B: c_int = 21;
pub const GHOSTTY_KEY_C: c_int = 22;
pub const GHOSTTY_KEY_D: c_int = 23;
pub const GHOSTTY_KEY_E: c_int = 24;
pub const GHOSTTY_KEY_F: c_int = 25;
pub const GHOSTTY_KEY_G: c_int = 26;
pub const GHOSTTY_KEY_H: c_int = 27;
pub const GHOSTTY_KEY_I: c_int = 28;
pub const GHOSTTY_KEY_J: c_int = 29;
pub const GHOSTTY_KEY_K: c_int = 30;
pub const GHOSTTY_KEY_L: c_int = 31;
pub const GHOSTTY_KEY_M: c_int = 32;
pub const GHOSTTY_KEY_N: c_int = 33;
pub const GHOSTTY_KEY_O: c_int = 34;
pub const GHOSTTY_KEY_P: c_int = 35;
pub const GHOSTTY_KEY_Q: c_int = 36;
pub const GHOSTTY_KEY_R: c_int = 37;
pub const GHOSTTY_KEY_S: c_int = 38;
pub const GHOSTTY_KEY_T: c_int = 39;
pub const GHOSTTY_KEY_U: c_int = 40;
pub const GHOSTTY_KEY_V: c_int = 41;
pub const GHOSTTY_KEY_W: c_int = 42;
pub const GHOSTTY_KEY_X: c_int = 43;
pub const GHOSTTY_KEY_Y: c_int = 44;
pub const GHOSTTY_KEY_Z: c_int = 45;
pub const GHOSTTY_KEY_MINUS: c_int = 46;
pub const GHOSTTY_KEY_PERIOD: c_int = 47;
pub const GHOSTTY_KEY_QUOTE: c_int = 48;
pub const GHOSTTY_KEY_SEMICOLON: c_int = 49;
pub const GHOSTTY_KEY_SLASH: c_int = 50;
// Functional Keys
pub const GHOSTTY_KEY_ALT_LEFT: c_int = 51;
pub const GHOSTTY_KEY_ALT_RIGHT: c_int = 52;
pub const GHOSTTY_KEY_BACKSPACE: c_int = 53;
pub const GHOSTTY_KEY_CAPS_LOCK: c_int = 54;
pub const GHOSTTY_KEY_CONTEXT_MENU: c_int = 55;
pub const GHOSTTY_KEY_CONTROL_LEFT: c_int = 56;
pub const GHOSTTY_KEY_CONTROL_RIGHT: c_int = 57;
pub const GHOSTTY_KEY_ENTER: c_int = 58;
pub const GHOSTTY_KEY_META_LEFT: c_int = 59;
pub const GHOSTTY_KEY_META_RIGHT: c_int = 60;
pub const GHOSTTY_KEY_SHIFT_LEFT: c_int = 61;
pub const GHOSTTY_KEY_SHIFT_RIGHT: c_int = 62;
pub const GHOSTTY_KEY_SPACE: c_int = 63;
pub const GHOSTTY_KEY_TAB: c_int = 64;
pub const GHOSTTY_KEY_CONVERT: c_int = 65;
pub const GHOSTTY_KEY_KANA_MODE: c_int = 66;
pub const GHOSTTY_KEY_NON_CONVERT: c_int = 67;
// Control Pad
pub const GHOSTTY_KEY_DELETE: c_int = 68;
pub const GHOSTTY_KEY_END: c_int = 69;
pub const GHOSTTY_KEY_HELP: c_int = 70;
pub const GHOSTTY_KEY_HOME: c_int = 71;
pub const GHOSTTY_KEY_INSERT: c_int = 72;
pub const GHOSTTY_KEY_PAGE_DOWN: c_int = 73;
pub const GHOSTTY_KEY_PAGE_UP: c_int = 74;
// Arrow Pad
pub const GHOSTTY_KEY_ARROW_DOWN: c_int = 75;
pub const GHOSTTY_KEY_ARROW_LEFT: c_int = 76;
pub const GHOSTTY_KEY_ARROW_RIGHT: c_int = 77;
pub const GHOSTTY_KEY_ARROW_UP: c_int = 78;
// Numpad Section
pub const GHOSTTY_KEY_NUM_LOCK: c_int = 79;
pub const GHOSTTY_KEY_NUMPAD_0: c_int = 80;
pub const GHOSTTY_KEY_NUMPAD_1: c_int = 81;
pub const GHOSTTY_KEY_NUMPAD_2: c_int = 82;
pub const GHOSTTY_KEY_NUMPAD_3: c_int = 83;
pub const GHOSTTY_KEY_NUMPAD_4: c_int = 84;
pub const GHOSTTY_KEY_NUMPAD_5: c_int = 85;
pub const GHOSTTY_KEY_NUMPAD_6: c_int = 86;
pub const GHOSTTY_KEY_NUMPAD_7: c_int = 87;
pub const GHOSTTY_KEY_NUMPAD_8: c_int = 88;
pub const GHOSTTY_KEY_NUMPAD_9: c_int = 89;
pub const GHOSTTY_KEY_NUMPAD_ADD: c_int = 90;
pub const GHOSTTY_KEY_NUMPAD_BACKSPACE: c_int = 91;
pub const GHOSTTY_KEY_NUMPAD_CLEAR: c_int = 92;
pub const GHOSTTY_KEY_NUMPAD_CLEAR_ENTRY: c_int = 93;
pub const GHOSTTY_KEY_NUMPAD_COMMA: c_int = 94;
pub const GHOSTTY_KEY_NUMPAD_DECIMAL: c_int = 95;
pub const GHOSTTY_KEY_NUMPAD_DIVIDE: c_int = 96;
pub const GHOSTTY_KEY_NUMPAD_ENTER: c_int = 97;
pub const GHOSTTY_KEY_NUMPAD_EQUAL: c_int = 98;
pub const GHOSTTY_KEY_NUMPAD_MEMORY_ADD: c_int = 99;
pub const GHOSTTY_KEY_NUMPAD_MEMORY_CLEAR: c_int = 100;
pub const GHOSTTY_KEY_NUMPAD_MEMORY_RECALL: c_int = 101;
pub const GHOSTTY_KEY_NUMPAD_MEMORY_STORE: c_int = 102;
pub const GHOSTTY_KEY_NUMPAD_MEMORY_SUBTRACT: c_int = 103;
pub const GHOSTTY_KEY_NUMPAD_MULTIPLY: c_int = 104;
pub const GHOSTTY_KEY_NUMPAD_PAREN_LEFT: c_int = 105;
pub const GHOSTTY_KEY_NUMPAD_PAREN_RIGHT: c_int = 106;
pub const GHOSTTY_KEY_NUMPAD_SUBTRACT: c_int = 107;
pub const GHOSTTY_KEY_NUMPAD_SEPARATOR: c_int = 108;
pub const GHOSTTY_KEY_NUMPAD_UP: c_int = 109;
pub const GHOSTTY_KEY_NUMPAD_DOWN: c_int = 110;
pub const GHOSTTY_KEY_NUMPAD_RIGHT: c_int = 111;
pub const GHOSTTY_KEY_NUMPAD_LEFT: c_int = 112;
pub const GHOSTTY_KEY_NUMPAD_BEGIN: c_int = 113;
pub const GHOSTTY_KEY_NUMPAD_HOME: c_int = 114;
pub const GHOSTTY_KEY_NUMPAD_END: c_int = 115;
pub const GHOSTTY_KEY_NUMPAD_INSERT: c_int = 116;
pub const GHOSTTY_KEY_NUMPAD_DELETE: c_int = 117;
pub const GHOSTTY_KEY_NUMPAD_PAGE_UP: c_int = 118;
pub const GHOSTTY_KEY_NUMPAD_PAGE_DOWN: c_int = 119;
// Function Keys
pub const GHOSTTY_KEY_ESCAPE: c_int = 120;
pub const GHOSTTY_KEY_F1: c_int = 121;
pub const GHOSTTY_KEY_F2: c_int = 122;
pub const GHOSTTY_KEY_F3: c_int = 123;
pub const GHOSTTY_KEY_F4: c_int = 124;
pub const GHOSTTY_KEY_F5: c_int = 125;
pub const GHOSTTY_KEY_F6: c_int = 126;
pub const GHOSTTY_KEY_F7: c_int = 127;
pub const GHOSTTY_KEY_F8: c_int = 128;
pub const GHOSTTY_KEY_F9: c_int = 129;
pub const GHOSTTY_KEY_F10: c_int = 130;
pub const GHOSTTY_KEY_F11: c_int = 131;
pub const GHOSTTY_KEY_F12: c_int = 132;
pub const GHOSTTY_KEY_F13: c_int = 133;
pub const GHOSTTY_KEY_F14: c_int = 134;
pub const GHOSTTY_KEY_F15: c_int = 135;
pub const GHOSTTY_KEY_F16: c_int = 136;
pub const GHOSTTY_KEY_F17: c_int = 137;
pub const GHOSTTY_KEY_F18: c_int = 138;
pub const GHOSTTY_KEY_F19: c_int = 139;
pub const GHOSTTY_KEY_F20: c_int = 140;
pub const GHOSTTY_KEY_F21: c_int = 141;
pub const GHOSTTY_KEY_F22: c_int = 142;
pub const GHOSTTY_KEY_F23: c_int = 143;
pub const GHOSTTY_KEY_F24: c_int = 144;
pub const GHOSTTY_KEY_F25: c_int = 145;
pub const GHOSTTY_KEY_PRINT_SCREEN: c_int = 148;
pub const GHOSTTY_KEY_SCROLL_LOCK: c_int = 149;
pub const GHOSTTY_KEY_PAUSE: c_int = 150;
// Legacy, Non-standard, and Special Keys
pub const GHOSTTY_KEY_COPY: c_int = 173;
pub const GHOSTTY_KEY_CUT: c_int = 174;
pub const GHOSTTY_KEY_PASTE: c_int = 175;

// -------------------------------------------------------------------
// Structs
// -------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_platform_linux_s {
    pub reserved: *mut c_void,
}

pub type ghostty_opengl_make_current_cb = unsafe extern "C" fn(*mut c_void) -> bool;
pub type ghostty_opengl_clear_current_cb = unsafe extern "C" fn(*mut c_void);
pub type ghostty_opengl_get_proc_address_cb =
    unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
pub type ghostty_opengl_swap_buffers_cb = unsafe extern "C" fn(*mut c_void);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_platform_opengl_s {
    pub userdata: *mut c_void,
    pub make_current: ghostty_opengl_make_current_cb,
    pub clear_current: ghostty_opengl_clear_current_cb,
    pub get_proc_address: ghostty_opengl_get_proc_address_cb,
    pub swap_buffers: ghostty_opengl_swap_buffers_cb,
}

#[repr(C)]
pub union ghostty_platform_u {
    pub macos: ghostty_platform_macos_s,
    pub ios: ghostty_platform_ios_s,
    pub opengl: ghostty_platform_opengl_s,
    pub linux_platform: ghostty_platform_linux_s,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_platform_macos_s {
    pub nsview: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_platform_ios_s {
    pub uiview: *mut c_void,
}

#[repr(C)]
pub struct ghostty_input_key_s {
    pub action: c_int, // ghostty_input_action_e
    pub mods: c_int,   // ghostty_input_mods_e
    pub consumed_mods: c_int,
    pub keycode: u32,
    pub text: *const c_char,
    pub unshifted_codepoint: u32,
    pub composing: bool,
}

pub type ghostty_io_write_cb = unsafe extern "C" fn(*mut c_void, *const c_char, usize);
pub type ghostty_renderer_event_cb = unsafe extern "C" fn(*mut c_void, c_int);
pub type ghostty_pty_tee_cb = unsafe extern "C" fn(*mut c_void, *const c_char, usize);

#[repr(C)]
pub struct ghostty_surface_config_s {
    pub platform_tag: c_int,
    pub platform: ghostty_platform_u,
    pub userdata: *mut c_void,
    pub scale_factor: f64,
    pub font_size: f32,
    pub working_directory: *const c_char,
    pub command: *const c_char,
    pub env_vars: *mut ghostty_env_var_s,
    pub env_var_count: usize,
    pub initial_input: *const c_char,
    pub wait_after_command: bool,
    pub context: c_int, // ghostty_surface_context_e
    pub io_mode: c_int, // ghostty_surface_io_mode_e (0 = exec)
    pub io_write_cb: Option<ghostty_io_write_cb>,
    pub io_write_userdata: *mut c_void,
    pub renderer_event_cb: Option<ghostty_renderer_event_cb>,
    pub pty_tee_cb: Option<ghostty_pty_tee_cb>,
    pub pty_tee_userdata: *mut c_void,
}

#[repr(C)]
pub struct ghostty_env_var_s {
    pub key: *const c_char,
    pub value: *const c_char,
}

#[repr(C)]
pub struct ghostty_surface_size_s {
    pub columns: u16,
    pub rows: u16,
    pub width_px: u32,
    pub height_px: u32,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_point_s {
    pub tag: c_int,   // ghostty_point_tag_e
    pub coord: c_int, // ghostty_point_coord_e
    pub x: u32,
    pub y: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_selection_s {
    pub top_left: ghostty_point_s,
    pub bottom_right: ghostty_point_s,
    pub rectangle: bool,
}

#[repr(C)]
pub struct ghostty_clipboard_content_s {
    pub mime: *const c_char,
    pub data: *const c_char,
}

#[repr(C)]
pub struct ghostty_text_s {
    pub tl_px_x: f64,
    pub tl_px_y: f64,
    pub offset_start: u32,
    pub offset_len: u32,
    pub text: *const c_char,
    pub text_len: usize,
}

// Target
#[repr(C)]
pub struct ghostty_target_s {
    pub tag: c_int, // GHOSTTY_TARGET_APP or GHOSTTY_TARGET_SURFACE
    pub target: ghostty_target_u,
}

#[repr(C)]
pub union ghostty_target_u {
    pub surface: ghostty_surface_t,
}

pub const GHOSTTY_TARGET_APP: c_int = 0;
pub const GHOSTTY_TARGET_SURFACE: c_int = 1;

// Action
#[repr(C)]
pub struct ghostty_action_s {
    pub tag: c_int,
    pub action: ghostty_action_u,
}

// We only need a subset of the action union — for matching on tag
// we just access the right field after checking the tag.
// Must be 48 bytes to match the C union (`ghostty_action_program_status_s`).
#[repr(C)]
pub union ghostty_action_u {
    pub scrollbar: ghostty_action_scrollbar_s,
    pub desktop_notification: ghostty_action_desktop_notification_s,
    pub set_title: ghostty_action_set_title_s,
    pub pwd: ghostty_action_pwd_s,
    pub open_url: ghostty_action_open_url_s,
    pub mouse_shape: ghostty_action_mouse_shape_e,
    pub mouse_visibility: ghostty_action_mouse_visibility_e,
    pub mouse_over_link: ghostty_action_mouse_over_link_s,
    pub child_exited: ghostty_surface_message_childexited_s,
    pub program_status: ghostty_action_program_status_s,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_action_program_status_s {
    pub event: c_int,
    pub state: c_int,
    pub kind: c_int,
    pub progress: i8,
    pub id: *const c_char,
    pub app: *const c_char,
    pub title: *const c_char,
    pub msg: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_action_scrollbar_s {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_action_desktop_notification_s {
    pub title: *const c_char,
    pub body: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_action_set_title_s {
    pub title: *const c_char,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_action_pwd_s {
    pub pwd: *const c_char,
    pub scrollbar: *const ghostty_action_scrollbar_s,
    pub scrollbar_revision: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_action_open_url_s {
    pub kind: c_int,
    pub url: *const c_char,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_action_mouse_over_link_s {
    pub url: *const c_char,
    pub len: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ghostty_surface_message_childexited_s {
    pub exit_code: u32,
    pub runtime_ms: u64,
}

// Runtime config (callbacks)
pub type ghostty_runtime_wakeup_cb = unsafe extern "C" fn(*mut c_void);
pub type ghostty_runtime_action_cb =
    unsafe extern "C" fn(ghostty_app_t, ghostty_target_s, ghostty_action_s) -> bool;
pub type ghostty_runtime_read_clipboard_cb =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_void) -> bool;
pub type ghostty_runtime_confirm_read_clipboard_cb =
    unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void, c_int);
pub type ghostty_runtime_write_clipboard_cb =
    unsafe extern "C" fn(*mut c_void, c_int, *const ghostty_clipboard_content_s, usize, bool);
pub type ghostty_runtime_close_surface_cb = unsafe extern "C" fn(*mut c_void, bool);
pub type ghostty_runtime_tmux_control_cb =
    unsafe extern "C" fn(*mut c_void, c_int, u32, *const u8, usize);

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ghostty_surface_scrollbar_s {
    pub total: u64,
    pub offset: u64,
    pub len: u64,
    pub row_space_revision: u64,
}

#[repr(C)]
pub struct ghostty_runtime_config_s {
    pub userdata: *mut c_void,
    pub supports_selection_clipboard: bool,
    pub wakeup_cb: ghostty_runtime_wakeup_cb,
    pub action_cb: ghostty_runtime_action_cb,
    pub read_clipboard_cb: ghostty_runtime_read_clipboard_cb,
    pub confirm_read_clipboard_cb: ghostty_runtime_confirm_read_clipboard_cb,
    pub write_clipboard_cb: ghostty_runtime_write_clipboard_cb,
    pub close_surface_cb: ghostty_runtime_close_surface_cb,
    pub tmux_control_cb: Option<ghostty_runtime_tmux_control_cb>,
}

// -------------------------------------------------------------------
// Functions
// -------------------------------------------------------------------

// GL functions via libepoxy (used by GTK4 for GL dispatch)
extern "C" {
    #[link_name = "epoxy_glViewport"]
    pub fn glViewport(x: c_int, y: c_int, width: c_int, height: c_int);
}

extern "C" {
    #[link_name = "gladLoaderLoadGLContext"]
    fn glad_loader_load_gl_context(context: *mut c_void) -> c_int;
    #[link_name = "gladLoaderUnloadGLContext"]
    fn glad_loader_unload_gl_context(context: *mut c_void);
}

/// Retain GLAD loader symbols in the final host executable for `libghostty.so`.
#[inline(never)]
pub fn ensure_glad_symbols_linked() {
    std::hint::black_box(glad_loader_load_gl_context as unsafe extern "C" fn(*mut c_void) -> c_int);
    std::hint::black_box(glad_loader_unload_gl_context as unsafe extern "C" fn(*mut c_void));
}

extern "C" {
    // Init
    pub fn ghostty_init(argc: usize, argv: *mut *mut c_char) -> c_int;

    // Config
    pub fn ghostty_config_new() -> ghostty_config_t;
    pub fn ghostty_config_free(config: ghostty_config_t);
    pub fn ghostty_config_get(
        config: ghostty_config_t,
        out: *mut c_void,
        key: *const c_char,
        key_len: usize,
    ) -> bool;
    pub fn ghostty_config_load_default_files(config: ghostty_config_t);
    pub fn ghostty_config_load_recursive_files(config: ghostty_config_t);
    pub fn ghostty_config_load_string(
        config: ghostty_config_t,
        contents: *const c_char,
        contents_len: usize,
        path: *const c_char,
    );
    pub fn ghostty_config_finalize(config: ghostty_config_t);
    pub fn ghostty_config_serialize(config: ghostty_config_t) -> ghostty_string_s;
    pub fn ghostty_string_free(value: ghostty_string_s);

    // App
    pub fn ghostty_app_new(
        config: *const ghostty_runtime_config_s,
        ghostty_config: ghostty_config_t,
    ) -> ghostty_app_t;
    pub fn ghostty_app_free(app: ghostty_app_t);
    pub fn ghostty_app_tick(app: ghostty_app_t);
    pub fn ghostty_app_update_config(app: ghostty_app_t, config: ghostty_config_t);
    pub fn ghostty_app_set_focus(app: ghostty_app_t, focused: bool);
    pub fn ghostty_app_set_color_scheme(app: ghostty_app_t, scheme: c_int);

    // Surface config
    pub fn ghostty_surface_config_new() -> ghostty_surface_config_s;

    // Surface
    pub fn ghostty_surface_new(
        app: ghostty_app_t,
        config: *const ghostty_surface_config_s,
    ) -> ghostty_surface_t;
    pub fn ghostty_surface_new_with_argv(
        app: ghostty_app_t,
        config: *const ghostty_surface_config_s,
        argv: *const *const c_char,
        argv_len: usize,
    ) -> ghostty_surface_t;
    pub fn ghostty_surface_free(surface: ghostty_surface_t);
    pub fn ghostty_surface_refresh(surface: ghostty_surface_t);
    pub fn ghostty_surface_display_unrealized(surface: ghostty_surface_t);
    pub fn ghostty_surface_display_realized(surface: ghostty_surface_t);
    pub fn ghostty_surface_draw(surface: ghostty_surface_t);
    pub fn ghostty_surface_set_content_scale(surface: ghostty_surface_t, x: f64, y: f64);
    pub fn ghostty_surface_set_focus(surface: ghostty_surface_t, focused: bool);
    pub fn ghostty_surface_set_occlusion(surface: ghostty_surface_t, visible: bool);
    pub fn ghostty_surface_set_size(surface: ghostty_surface_t, width: u32, height: u32);
    pub fn ghostty_surface_size(surface: ghostty_surface_t) -> ghostty_surface_size_s;
    pub fn ghostty_surface_process_exited(surface: ghostty_surface_t) -> bool;
    pub fn ghostty_surface_key(surface: ghostty_surface_t, event: ghostty_input_key_s) -> bool;
    pub fn ghostty_surface_key_with_key(
        surface: ghostty_surface_t,
        event: ghostty_input_key_s,
        resolved_key: c_int,
    ) -> bool;
    pub fn ghostty_surface_text(surface: ghostty_surface_t, text: *const c_char, len: usize);
    pub fn ghostty_surface_preedit(surface: ghostty_surface_t, text: *const c_char, len: usize);
    pub fn ghostty_surface_mouse_button(
        surface: ghostty_surface_t,
        state: c_int,
        button: c_int,
        mods: c_int,
    ) -> bool;
    pub fn ghostty_surface_mouse_captured(surface: ghostty_surface_t) -> bool;
    pub fn ghostty_surface_mouse_pos(surface: ghostty_surface_t, x: f64, y: f64, mods: c_int);
    pub fn ghostty_surface_mouse_scroll(surface: ghostty_surface_t, x: f64, y: f64, mods: c_int);
    pub fn ghostty_surface_ime_point(
        surface: ghostty_surface_t,
        x: *mut f64,
        y: *mut f64,
        width: *mut f64,
        height: *mut f64,
    );
    pub fn ghostty_surface_request_close(surface: ghostty_surface_t);
    pub fn ghostty_surface_update_config(surface: ghostty_surface_t, config: ghostty_config_t);
    pub fn ghostty_surface_font_size(surface: ghostty_surface_t) -> f32;
    pub fn ghostty_surface_font_resolve_json(
        surface: ghostty_surface_t,
        cluster: *const c_char,
        cluster_len: usize,
        bold: bool,
        italic: bool,
        constraint_width: u8,
    ) -> ghostty_string_s;
    pub fn ghostty_surface_set_color_scheme(surface: ghostty_surface_t, scheme: c_int);

    // Binding actions
    pub fn ghostty_surface_binding_action(
        surface: ghostty_surface_t,
        action: *const c_char,
        action_len: usize,
    ) -> bool;
    pub fn ghostty_surface_has_selection(surface: ghostty_surface_t) -> bool;
    pub fn ghostty_surface_read_selection(
        surface: ghostty_surface_t,
        text: *mut ghostty_text_s,
    ) -> bool;
    pub fn ghostty_surface_read_text(
        surface: ghostty_surface_t,
        selection: ghostty_selection_s,
        text: *mut ghostty_text_s,
    ) -> bool;
    pub fn ghostty_surface_scrollbar(
        surface: ghostty_surface_t,
        scrollbar: *mut ghostty_surface_scrollbar_s,
    ) -> bool;
    pub fn ghostty_surface_read_screen_clipboard_text(
        surface: ghostty_surface_t,
        top_y: u32,
        bottom_y: u32,
        max_bytes: usize,
        text: *mut ghostty_text_s,
    ) -> bool;
    pub fn ghostty_surface_free_text(surface: ghostty_surface_t, text: *mut ghostty_text_s);

    // Clipboard
    pub fn ghostty_surface_complete_clipboard_request(
        surface: ghostty_surface_t,
        data: *const c_char,
        state: *mut c_void,
        confirmed: bool,
    );
}

#[cfg(all(test, target_pointer_width = "64"))]
mod tests {
    use super::*;
    use std::mem::{align_of, offset_of, size_of};

    #[test]
    fn embedding_struct_layouts_match_ghostty_header() {
        assert_eq!(size_of::<ghostty_input_key_s>(), 32);
        assert_eq!(align_of::<ghostty_input_key_s>(), 8);
        assert_eq!(offset_of!(ghostty_input_key_s, composing), 28);

        assert_eq!(size_of::<ghostty_platform_u>(), 40);
        assert_eq!(align_of::<ghostty_platform_u>(), 8);

        assert_eq!(size_of::<ghostty_surface_config_s>(), 168);
        assert_eq!(align_of::<ghostty_surface_config_s>(), 8);
        assert_eq!(offset_of!(ghostty_surface_config_s, renderer_event_cb), 144);
        assert_eq!(offset_of!(ghostty_surface_config_s, pty_tee_cb), 152);
        assert_eq!(offset_of!(ghostty_surface_config_s, pty_tee_userdata), 160);

        assert_eq!(size_of::<ghostty_runtime_config_s>(), 72);
        assert_eq!(align_of::<ghostty_runtime_config_s>(), 8);
        assert_eq!(offset_of!(ghostty_runtime_config_s, read_clipboard_cb), 32);
        assert_eq!(offset_of!(ghostty_runtime_config_s, tmux_control_cb), 64);

        assert_eq!(size_of::<ghostty_surface_scrollbar_s>(), 32);
        assert_eq!(align_of::<ghostty_surface_scrollbar_s>(), 8);
        assert_eq!(
            offset_of!(ghostty_surface_scrollbar_s, row_space_revision),
            24
        );

        assert_eq!(size_of::<ghostty_action_program_status_s>(), 48);
        assert_eq!(align_of::<ghostty_action_program_status_s>(), 8);
        assert_eq!(size_of::<ghostty_action_u>(), 48);
        assert_eq!(align_of::<ghostty_action_u>(), 8);
        assert_eq!(size_of::<ghostty_action_s>(), 56);
        assert_eq!(offset_of!(ghostty_action_s, action), 8);
        assert_eq!(size_of::<ghostty_action_pwd_s>(), 24);
        assert_eq!(size_of::<ghostty_surface_message_childexited_s>(), 16);
    }
}
