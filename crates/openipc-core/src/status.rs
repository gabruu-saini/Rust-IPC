use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    #[default]
    Idle,
    Connecting,
    Playing,
    Paused,
    Reconnecting,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CameraStatus {
    Online,
    Connecting,
    Attention,
    Offline,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CameraStatusReason {
    #[default]
    None,
    Connecting,
    Probing,
    StreamErrorButReachable,
    StreamError,
    Unreachable,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CameraStatusInputs {
    pub session: Option<SessionState>,
    pub reachable: Option<bool>,
    pub probe_in_flight: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CameraStatusResult {
    pub status: CameraStatus,
    pub reason: CameraStatusReason,
}

/// Pure status resolution policy: a live session outranks reachability,
/// while a faulted stream combined with a reachable port resolves to Attention.
pub struct CameraStatusPolicy;

impl CameraStatusPolicy {
    pub fn resolve(input: CameraStatusInputs) -> CameraStatusResult {
        if let Some(state) = input.session {
            match state {
                SessionState::Playing | SessionState::Paused => {
                    return CameraStatusResult {
                        status: CameraStatus::Online,
                        reason: CameraStatusReason::None,
                    };
                }
                SessionState::Connecting | SessionState::Reconnecting => {
                    return CameraStatusResult {
                        status: CameraStatus::Connecting,
                        reason: CameraStatusReason::Connecting,
                    };
                }
                SessionState::Failed => {
                    return if input.reachable == Some(true) {
                        CameraStatusResult {
                            status: CameraStatus::Attention,
                            reason: CameraStatusReason::StreamErrorButReachable,
                        }
                    } else {
                        CameraStatusResult {
                            status: CameraStatus::Offline,
                            reason: CameraStatusReason::StreamError,
                        }
                    };
                }
                SessionState::Idle => {}
            }
        }

        if input.probe_in_flight {
            return CameraStatusResult {
                status: CameraStatus::Connecting,
                reason: CameraStatusReason::Probing,
            };
        }

        match input.reachable {
            Some(true) => CameraStatusResult {
                status: CameraStatus::Online,
                reason: CameraStatusReason::None,
            },
            Some(false) => CameraStatusResult {
                status: CameraStatus::Offline,
                reason: CameraStatusReason::Unreachable,
            },
            None => CameraStatusResult {
                status: CameraStatus::Unknown,
                reason: CameraStatusReason::None,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct HealthRollup {
    pub total: usize,
    pub online: usize,
    pub connecting: usize,
    pub attention: usize,
    pub offline: usize,
    pub unknown: usize,
}

impl HealthRollup {
    pub fn from_statuses(statuses: impl IntoIterator<Item = CameraStatus>) -> Self {
        let mut rollup = Self::default();
        for status in statuses {
            rollup.total += 1;
            match status {
                CameraStatus::Online => rollup.online += 1,
                CameraStatus::Connecting => rollup.connecting += 1,
                CameraStatus::Attention => rollup.attention += 1,
                CameraStatus::Offline => rollup.offline += 1,
                CameraStatus::Unknown => rollup.unknown += 1,
            }
        }
        rollup
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_stream_on_reachable_camera_is_attention() {
        let res = CameraStatusPolicy::resolve(CameraStatusInputs {
            session: Some(SessionState::Failed),
            reachable: Some(true),
            probe_in_flight: false,
        });
        assert_eq!(res.status, CameraStatus::Attention);
        assert_eq!(res.reason, CameraStatusReason::StreamErrorButReachable);
    }

    #[test]
    fn playing_session_overrides_stale_unreachable_probe() {
        let res = CameraStatusPolicy::resolve(CameraStatusInputs {
            session: Some(SessionState::Playing),
            reachable: Some(false),
            probe_in_flight: false,
        });
        assert_eq!(res.status, CameraStatus::Online);
    }
}
