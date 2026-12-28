use ore_api::emissions::emission_amounts;

/// Winning-tile reward and motherlode mint for the current circulating supply.
pub fn current_emission(circulating: u64) -> (u64, u64) {
    let (main, motherlode, _) = emission_amounts(circulating);
    (main, motherlode)
}

/// Reward already written on a settled round, or the live schedule when it is still open.
pub fn settled_or_scheduled_reward(stored: u64, circulating: u64) -> u64 {
    if stored > 0 {
        stored
    } else {
        current_emission(circulating).0
    }
}
