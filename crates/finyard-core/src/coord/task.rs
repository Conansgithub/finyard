//! 交办的 5 种状态，和「交办必有下文」要用的异常种类。

use super::event::Kind;
use serde::{Deserialize, Serialize};

/// 交办发出以后多久没确认送达就算「没送达」（秒）。
pub const DELIVER_TIMEOUT_SECS: u64 = 60;

/// 交办 5 态。只往前走：`sent → delivered → working → returned | failed`，中间可以跳，到了最后两种就不再动。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Sent,
    Delivered,
    Working,
    Returned,
    Failed,
}

impl TaskState {
    /// 了结了：交回或失败。
    pub fn closed(self) -> bool {
        matches!(self, TaskState::Returned | TaskState::Failed)
    }

    fn rank(self) -> u8 {
        match self {
            TaskState::Sent => 0,
            TaskState::Delivered => 1,
            TaskState::Working => 2,
            TaskState::Returned | TaskState::Failed => 3,
        }
    }

    /// 能不能从这一态走到 `to`：没了结，并且 `to` 在后面。
    pub fn can_go(self, to: TaskState) -> bool {
        !self.closed() && to.rank() > self.rank()
    }

    /// 这种事件把交办带到哪一态。和交办状态无关的事件（含只记一笔的 `task_progress`）是 `None`。
    pub fn after(kind: Kind) -> Option<TaskState> {
        match kind {
            Kind::TaskSent => Some(TaskState::Sent),
            Kind::TaskDelivered => Some(TaskState::Delivered),
            Kind::TaskWorking => Some(TaskState::Working),
            Kind::TaskReturned => Some(TaskState::Returned),
            Kind::TaskFailed => Some(TaskState::Failed),
            _ => None,
        }
    }
}

/// 异常的种类（待处理 4 类里 `anomaly` 那一类的细分）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Anomaly {
    /// 交办发出 [`DELIVER_TIMEOUT_SECS`] 秒没确认送达
    Undelivered,
    /// 接了活的那一轮结束了，既没交回（`report_result`）也没上报（`escalate`）
    UnclosedTurn,
    /// 到了约定的时间还没交回
    Timeout,
    /// 很久没动静，可能卡住了
    Stuck,
    /// 代理进程自己退了
    Exited,
    /// 到了轮数或花费的上限
    Limit,
    /// 代理自己上报做不了（`escalate`）
    Escalated,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn five_states_only_move_forward() {
        use TaskState::*;
        let all = [Sent, Delivered, Working, Returned, Failed];
        let names: Vec<String> = all.iter().map(|s| serde_json::to_value(s).unwrap().as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["sent", "delivered", "working", "returned", "failed"]);
        for (from, to, ok) in [
            (Sent, Delivered, true),
            (Sent, Working, true),
            (Sent, Failed, true),
            (Delivered, Working, true),
            (Working, Returned, true),
            (Working, Failed, true),
            (Working, Delivered, false),
            (Delivered, Sent, false),
            (Sent, Sent, false),
            (Returned, Failed, false),
            (Failed, Returned, false),
            (Returned, Working, false),
        ] {
            assert_eq!(from.can_go(to), ok, "{from:?} → {to:?}");
        }
        assert!(Returned.closed() && Failed.closed() && !Working.closed());
    }

    /// 汇报进展不改状态（只记录不叫醒）。
    #[test]
    fn progress_changes_nothing() {
        assert_eq!(TaskState::after(Kind::TaskProgress), None);
        assert_eq!(TaskState::after(Kind::TurnEnded), None);
        assert_eq!(TaskState::after(Kind::TaskReturned), Some(TaskState::Returned));
    }

    #[test]
    fn anomaly_names() {
        let v = serde_json::to_value([Anomaly::Undelivered, Anomaly::UnclosedTurn, Anomaly::Escalated]).unwrap();
        assert_eq!(v, serde_json::json!(["undelivered", "unclosed_turn", "escalated"]));
        assert_eq!(DELIVER_TIMEOUT_SECS, 60);
    }
}
