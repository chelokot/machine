use serde::{Deserialize, Serialize};

pub const GIBIBYTE: u64 = 1024 * 1024 * 1024;
pub const PATIENCE_SECONDS: i64 = 600;
const RESERVED_MEMORY_SHARE: u64 = 10;
const GUESS_HOLDS_SECONDS: i64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Need {
    pub cores: f64,
    pub memory: u64,
    pub vram: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Capacity {
    pub cores: f64,
    pub memory_total: u64,
    pub memory_available: u64,
    pub vram_total: u64,
    pub vram_available: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Running {
    pub need: Need,
    pub memory_used: u64,
    pub vram_used: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Waiting {
    pub need: Need,
    pub short: bool,
    pub urgent: bool,
    pub since: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Obstacle {
    Cores,
    Memory,
    Vram,
    Turn,
}

impl Obstacle {
    pub fn text(self) -> &'static str {
        match self {
            Self::Cores => "the processor is taken",
            Self::Memory => "there is not enough free memory",
            Self::Vram => "there is not enough free GPU memory",
            Self::Turn => "a bigger command has waited long enough to go first",
        }
    }
}

pub fn guess_or_seen(guess: u64, seen: u64, ran: i64) -> u64 {
    if ran < GUESS_HOLDS_SECONDS { guess } else { seen }
}

struct Room {
    cores: f64,
    memory: u64,
    vram: u64,
}

impl Capacity {
    fn reserved(&self) -> u64 {
        self.memory_total / RESERVED_MEMORY_SHARE
    }

    pub fn limit(&self, need: Need) -> Need {
        Need {
            cores: need.cores.min(self.cores),
            memory: need.memory.min(self.memory_total - self.reserved()),
            vram: need.vram.min(self.vram_total),
        }
    }

    fn room(&self, running: &[Running]) -> Room {
        let promised = |need: fn(&Running) -> u64, used: fn(&Running) -> u64| -> u64 { running.iter().map(|job| need(job).saturating_sub(used(job))).sum() };
        Room {
            cores: self.cores - running.iter().map(|job| job.need.cores).sum::<f64>(),
            memory: self
                .memory_available
                .saturating_sub(self.reserved() + promised(|job| job.need.memory, |job| job.memory_used)),
            vram: self.vram_available.saturating_sub(promised(|job| job.need.vram, |job| job.vram_used)),
        }
    }
}

impl Room {
    fn obstacle(&self, need: Need) -> Option<Obstacle> {
        if need.vram > self.vram {
            Some(Obstacle::Vram)
        } else if need.memory > self.memory {
            Some(Obstacle::Memory)
        } else if need.vram == 0 && need.cores > self.cores {
            Some(Obstacle::Cores)
        } else {
            None
        }
    }
}

fn is_patient(waiting: &Waiting, now: i64) -> bool {
    now - waiting.since > PATIENCE_SECONDS
}

pub fn order(waiting: &[Waiting], now: i64) -> Vec<usize> {
    let mut order: Vec<usize> = (0..waiting.len()).collect();
    order.sort_by_key(|index| {
        let job = &waiting[*index];
        let goes_first = job.urgent || is_patient(job, now);
        (!goes_first, !goes_first && !job.short, job.since)
    });
    order
}

pub fn decide(capacity: &Capacity, running: &[Running], waiting: &[Waiting], now: i64) -> Vec<Option<Obstacle>> {
    let mut room = capacity.room(running);
    let mut decisions = vec![None; waiting.len()];
    let mut someone_is_owed_a_turn = false;
    let mut nothing_runs = running.is_empty();
    for index in order(waiting, now) {
        let need = capacity.limit(waiting[index].need);
        let is_patient = is_patient(&waiting[index], now);
        let obstacle = room.obstacle(need).filter(|_| !(nothing_runs && is_patient));
        decisions[index] = obstacle.map(|obstacle| if someone_is_owed_a_turn { Obstacle::Turn } else { obstacle });
        nothing_runs &= obstacle.is_some();
        someone_is_owed_a_turn |= obstacle.is_some() && is_patient;
        if obstacle.is_none() || is_patient {
            room.cores -= need.cores;
            room.memory = room.memory.saturating_sub(need.memory);
            room.vram = room.vram.saturating_sub(need.vram);
        }
    }
    decisions
}
