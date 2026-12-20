use magicdown_protocol::{PostQueueAction, ScheduleRule};
use std::process::Command;
use std::time::Duration;
use windows_sys::Win32::Foundation::SYSTEMTIME;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScheduleTransitionKind {
    Start,
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DueTransition {
    pub queue_id: String,
    pub kind: ScheduleTransitionKind,
    pub delay: Duration,
}

/// Parses `"HH:MM"` into `(hour, minute)`.
pub fn parse_hhmm(s: &str) -> Option<(u8, u8)> {
    let (h_str, m_str) = s.trim().split_once(':')?;
    if h_str.len() != 2 || m_str.len() != 2 {
        return None;
    }
    let hh: u8 = h_str.parse().ok()?;
    let mm: u8 = m_str.parse().ok()?;
    if hh <= 23 && mm <= 59 {
        Some((hh, mm))
    } else {
        None
    }
}

/// Returns true if `days_mask` enables `weekday_mon0` (0 = Monday .. 6 = Sunday).
pub fn is_day_enabled(days_mask: u8, weekday_mon0: u8) -> bool {
    if weekday_mon0 >= 7 {
        return false;
    }
    (days_mask & (1u8 << weekday_mon0)) != 0
}

/// Returns current local `(weekday_mon0, hour, minute, second)` from Windows `GetLocalTime`.
pub fn current_local_time_parts() -> (u8, u8, u8, u8) {
    unsafe extern "system" {
        fn GetLocalTime(lp_system_time: *mut SYSTEMTIME);
    }
    let mut st = SYSTEMTIME {
        wYear: 0,
        wMonth: 0,
        wDayOfWeek: 0,
        wDay: 0,
        wHour: 0,
        wMinute: 0,
        wSecond: 0,
        wMilliseconds: 0,
    };
    unsafe {
        GetLocalTime(&mut st);
    }
    // Windows wDayOfWeek: 0 = Sunday, 1 = Monday .. 6 = Saturday.
    let weekday_mon0 = if st.wDayOfWeek == 0 {
        6
    } else {
        (st.wDayOfWeek - 1) as u8
    };
    (
        weekday_mon0,
        st.wHour as u8,
        st.wMinute as u8,
        st.wSecond as u8,
    )
}

/// Computes the earliest upcoming start/stop transition across all enabled `rules`.
pub fn next_transition_after(
    rules: &[ScheduleRule],
    now_weekday_mon0: u8,
    now_hh: u8,
    now_mm: u8,
    now_ss: u8,
) -> Option<DueTransition> {
    next_transitions_after(rules, now_weekday_mon0, now_hh, now_mm, now_ss)
        .into_iter()
        .next()
}

/// Computes ALL earliest upcoming start/stop transitions tied for the minimum delay,
/// so co-scheduled rules sharing the exact same `HH:MM` all execute without being dropped.
pub fn next_transitions_after(
    rules: &[ScheduleRule],
    now_weekday_mon0: u8,
    now_hh: u8,
    now_mm: u8,
    now_ss: u8,
) -> Vec<DueTransition> {
    let now_secs_in_day = (now_hh as u64) * 3600 + (now_mm as u64) * 60 + (now_ss as u64);
    let mut min_delay: Option<Duration> = None;
    let mut due_list: Vec<DueTransition> = Vec::new();

    for rule in rules {
        if !rule.enabled || rule.days_mask == 0 {
            continue;
        }
        let candidates = [
            (
                rule.start_hhmm.as_deref().and_then(parse_hhmm),
                ScheduleTransitionKind::Start,
            ),
            (
                rule.stop_hhmm.as_deref().and_then(parse_hhmm),
                ScheduleTransitionKind::Stop,
            ),
        ];

        for (hhmm_opt, kind) in candidates {
            let Some((hh, mm)) = hhmm_opt else {
                continue;
            };
            let target_secs = (hh as u64) * 3600 + (mm as u64) * 60;

            for day_offset in 0u8..=7u8 {
                let day = (now_weekday_mon0 + day_offset) % 7;
                if !is_day_enabled(rule.days_mask, day) {
                    continue;
                }
                if day_offset == 0 && target_secs <= now_secs_in_day {
                    continue;
                }
                let secs_away = if day_offset == 0 {
                    target_secs - now_secs_in_day
                } else {
                    (day_offset as u64) * 86_400 + target_secs - now_secs_in_day
                };
                let delay = Duration::from_secs(secs_away);
                let transition = DueTransition {
                    queue_id: rule.queue_id.clone(),
                    kind,
                    delay,
                };
                match min_delay {
                    None => {
                        min_delay = Some(delay);
                        due_list.push(transition);
                    }
                    Some(cur) if delay < cur => {
                        min_delay = Some(delay);
                        due_list.clear();
                        due_list.push(transition);
                    }
                    Some(cur) if delay == cur => {
                        due_list.push(transition);
                    }
                    Some(_) => {}
                }
                break;
            }
        }
    }

    due_list
}

/// Abstraction over OS power/exit actions so post-queue execution can be tested deterministically.
pub trait PowerActionExecutor: Send + Sync {
    fn execute(&self, action: PostQueueAction) -> Result<(), String>;
}

/// Default Windows implementation for post-queue power actions.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsPowerExecutor;

impl PowerActionExecutor for WindowsPowerExecutor {
    fn execute(&self, action: PostQueueAction) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        use std::os::windows::process::CommandExt;
        #[cfg(target_os = "windows")]
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        match action {
            PostQueueAction::None | PostQueueAction::ExitDaemon => Ok(()),
            PostQueueAction::Sleep => {
                let mut cmd = Command::new("rundll32.exe");
                cmd.args(["powrprof.dll,SetSuspendState", "0,1,0"]);
                #[cfg(target_os = "windows")]
                cmd.creation_flags(CREATE_NO_WINDOW);
                cmd.spawn().map_err(|e| e.to_string())?;
                Ok(())
            }
            PostQueueAction::Hibernate => {
                let mut cmd = Command::new("shutdown.exe");
                cmd.args(["/h"]);
                #[cfg(target_os = "windows")]
                cmd.creation_flags(CREATE_NO_WINDOW);
                cmd.spawn().map_err(|e| e.to_string())?;
                Ok(())
            }
            PostQueueAction::Shutdown => {
                let mut cmd = Command::new("shutdown.exe");
                cmd.args(["/s", "/t", "0"]);
                #[cfg(target_os = "windows")]
                cmd.creation_flags(CREATE_NO_WINDOW);
                cmd.spawn().map_err(|e| e.to_string())?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct MockPowerExecutor {
        executed: Arc<Mutex<Vec<PostQueueAction>>>,
    }

    impl PowerActionExecutor for MockPowerExecutor {
        fn execute(&self, action: PostQueueAction) -> Result<(), String> {
            self.executed.lock().unwrap().push(action);
            Ok(())
        }
    }

    #[test]
    fn next_transition_calculates_same_day_and_next_week() {
        let rules = vec![
            ScheduleRule {
                id: "s1".into(),
                queue_id: "main".into(),
                start_hhmm: Some("23:00".into()),
                stop_hhmm: Some("06:00".into()),
                days_mask: 0b0000_0001, // Monday only
                enabled: true,
            },
            ScheduleRule {
                id: "s2".into(),
                queue_id: "media".into(),
                start_hhmm: Some("10:00".into()),
                stop_hhmm: None,
                days_mask: 0b0111_1111,
                enabled: false, // disabled rule ignored
            },
        ];

        // Monday 22:59:30 -> 30s until 23:00 Start
        let next = next_transition_after(&rules, 0, 22, 59, 30).unwrap();
        assert_eq!(next.queue_id, "main");
        assert_eq!(next.kind, ScheduleTransitionKind::Start);
        assert_eq!(next.delay, Duration::from_secs(30));

        // Monday 23:30:00 -> next Monday 06:00:00
        let next_wk = next_transition_after(&rules, 0, 23, 30, 0).unwrap();
        assert_eq!(next_wk.kind, ScheduleTransitionKind::Stop);
        assert_eq!(next_wk.delay, Duration::from_secs(6 * 86_400 + 6 * 3600 + 1800));
    }

    #[test]
    fn next_transitions_returns_all_coscheduled_rules_at_same_hhmm() {
        let rules = vec![
            ScheduleRule {
                id: "s1".into(),
                queue_id: "main".into(),
                start_hhmm: Some("23:00".into()),
                stop_hhmm: None,
                days_mask: 0b0111_1111,
                enabled: true,
            },
            ScheduleRule {
                id: "s2".into(),
                queue_id: "media".into(),
                start_hhmm: Some("23:00".into()),
                stop_hhmm: None,
                days_mask: 0b0111_1111,
                enabled: true,
            },
            ScheduleRule {
                id: "s3".into(),
                queue_id: "night".into(),
                start_hhmm: None,
                stop_hhmm: Some("23:00".into()),
                days_mask: 0b0111_1111,
                enabled: true,
            },
        ];

        let due = next_transitions_after(&rules, 0, 22, 59, 0);
        assert_eq!(due.len(), 3);
        assert!(due.iter().all(|d| d.delay == Duration::from_secs(60)));
        assert!(due.iter().any(|d| d.queue_id == "main" && d.kind == ScheduleTransitionKind::Start));
        assert!(due.iter().any(|d| d.queue_id == "media" && d.kind == ScheduleTransitionKind::Start));
        assert!(due.iter().any(|d| d.queue_id == "night" && d.kind == ScheduleTransitionKind::Stop));
    }

    #[test]
    fn mock_power_executor_records_actions() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let exec = MockPowerExecutor {
            executed: Arc::clone(&log),
        };
        exec.execute(PostQueueAction::Sleep).unwrap();
        exec.execute(PostQueueAction::Shutdown).unwrap();
        assert_eq!(
            *log.lock().unwrap(),
            vec![PostQueueAction::Sleep, PostQueueAction::Shutdown]
        );
    }
}
