use thiserror::Error;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Toward the agent (captured observation data).
    ToAgent,
    /// From the agent (e.g. input actions or planner requests).
    FromAgent,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ByteClass {
    MediaPayload,
    ControlMessage,
    TransportOverhead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
#[error(
    "byte budget exceeded: attempted {requested_bytes} bytes with current total {current_total} and limit {limit_bytes}"
)]
pub struct BudgetExceeded {
    pub requested_bytes: u64,
    pub current_total: u64,
    pub limit_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LedgerSnapshot {
    pub media_to_agent_bytes: u64,
    pub media_from_agent_bytes: u64,
    pub control_bytes: u64,
    pub overhead_bytes: u64,
    pub total_bytes: u64,
    pub limit_bytes: u64,
}

impl LedgerSnapshot {
    pub fn within_budget(&self) -> bool {
        self.total_bytes <= self.limit_bytes
    }
}

/// Single task byte ledger.  Every charged byte counts in `total_bytes`
/// regardless of direction or class.  A charge that would exceed the limit is
/// rejected atomically without increasing the total; the caller must stop the
/// stream before sending more data.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrafficLedger {
    limit_bytes: u64,
    media_to_agent_bytes: u64,
    media_from_agent_bytes: u64,
    control_bytes: u64,
    overhead_bytes: u64,
    total_bytes: u64,
}

impl TrafficLedger {
    pub fn new(limit_bytes: u64) -> Self {
        Self {
            limit_bytes,
            media_to_agent_bytes: 0,
            media_from_agent_bytes: 0,
            control_bytes: 0,
            overhead_bytes: 0,
            total_bytes: 0,
        }
    }

    pub fn can_afford(&self, bytes: u64) -> bool {
        self.total_bytes
            .checked_add(bytes)
            .is_some_and(|total| total <= self.limit_bytes)
    }

    pub fn charge(
        &mut self,
        direction: Direction,
        class: ByteClass,
        bytes: u64,
    ) -> Result<(), BudgetExceeded> {
        let requested = self.total_bytes.checked_add(bytes);
        let exceeds = match requested {
            Some(total) => total > self.limit_bytes,
            None => true,
        };
        if exceeds {
            return Err(BudgetExceeded {
                requested_bytes: bytes,
                current_total: self.total_bytes,
                limit_bytes: self.limit_bytes,
            });
        }
        self.total_bytes = requested.unwrap_or(self.total_bytes);
        match class {
            ByteClass::MediaPayload => match direction {
                Direction::ToAgent => self.media_to_agent_bytes += bytes,
                Direction::FromAgent => self.media_from_agent_bytes += bytes,
            },
            ByteClass::ControlMessage => self.control_bytes += bytes,
            ByteClass::TransportOverhead => self.overhead_bytes += bytes,
        }
        Ok(())
    }

    pub fn snapshot(&self) -> LedgerSnapshot {
        LedgerSnapshot {
            media_to_agent_bytes: self.media_to_agent_bytes,
            media_from_agent_bytes: self.media_from_agent_bytes,
            control_bytes: self.control_bytes,
            overhead_bytes: self.overhead_bytes,
            total_bytes: self.total_bytes,
            limit_bytes: self.limit_bytes,
        }
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn limit_bytes(&self) -> u64 {
        self.limit_bytes
    }

    pub fn remaining_bytes(&self) -> u64 {
        self.limit_bytes.saturating_sub(self.total_bytes)
    }
}
