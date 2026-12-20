/// `QUNS_ACCEPTS_NOTIFICATIONS`: notifications are welcome (normal desktop).
pub const QUNS_ACCEPTS_NOTIFICATIONS: i32 = 5;
/// `QUNS_APP`: a Windows Store app is full-screen, notifications are still allowed.
pub const QUNS_APP: i32 = 7;

/// Whether a notification chime may play: the user enabled sounds, and Windows reports that it
/// accepts notifications (`SHQueryUserNotificationState`).
///
/// `QUNS_BUSY` (2), `QUNS_RUNNING_D3D_FULL_SCREEN` (3) and `QUNS_PRESENTATION_MODE` (4) mute it.
/// `QUNS_QUIET_TIME` (6) is **not** Focus Assist: Microsoft documents it as the first hour after
/// a new user's first logon, while Windows finishes initial setup. Focus Assist has no reading in
/// this enum, so this gate cannot claim to honour it. An unknown state (query failed) does not
/// block the sound.
pub fn sound_allowed(sound_enabled: bool, notification_state: Option<i32>) -> bool {
    sound_enabled
        && match notification_state {
            Some(state) => state == QUNS_ACCEPTS_NOTIFICATIONS || state == QUNS_APP,
            None => true,
        }
}
