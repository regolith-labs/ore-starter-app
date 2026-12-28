use ore_api::emissions::emission_amounts;

/// Reward already written on a settled round, or the live schedule when it is still open.
pub fn settled_or_scheduled_reward(stored: u64, circulating: u64) -> u64 {
    if stored > 0 {
        stored
    } else {
        emission_amounts(circulating).0
    }
}
