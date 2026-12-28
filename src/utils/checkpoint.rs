use ore_api::state::{Miner, Round};

/// Uncheckpointed SOL and ORE for one miner on one round.
///
/// `winning_square` is the revealed tile (`rng % 25`), not the raw rng.
/// `top_miner_reward` is chosen by the caller: open rounds pass
/// `settled_or_scheduled_reward`, settled rounds pass the stored reward.
/// `motherlode` is the ORE jackpot to share on the winning tile, or zero
/// when the round missed it.
pub fn checkpoint_rewards(
    round: &Round,
    miner: &Miner,
    winning_square: usize,
    rng: u64,
    top_miner_reward: u64,
    motherlode: u64,
) -> (u64, u64) {
    if winning_square >= 25 {
        return (0, 0);
    }

    let is_split_reward = round.is_split_reward(winning_square);
    let top_miner_sample = round.top_miner_sample(rng, winning_square);
    let deployed = miner.sol[winning_square];
    let is_top_miner = deployed > 0
        && top_miner_sample >= miner.sol_cumulative[winning_square]
        && top_miner_sample < miner.sol_cumulative[winning_square] + deployed;

    let mut sol_rewards = 0u64;
    for i in 0..25 {
        if miner.sol[i] == 0 {
            continue;
        }
        let sq_total = round.sol[i];
        if sq_total == 0 {
            continue;
        }
        let sq_admin = (sq_total / 100).max(1);
        let sq_protocol = if i != winning_square {
            (sq_total.saturating_sub(sq_admin) / 10).max(1)
        } else {
            0
        };
        let sq_returned = sq_total.saturating_sub(sq_admin + sq_protocol);
        sol_rewards += (miner.sol[i] as u128 * sq_returned as u128 / sq_total as u128) as u64;
    }

    let mut ore_rewards = 0u64;
    let winning_total = round.sol[winning_square];
    if winning_total > 0 {
        if is_split_reward {
            ore_rewards +=
                (top_miner_reward as u128 * deployed as u128 / winning_total as u128) as u64;
        } else if is_top_miner {
            ore_rewards += top_miner_reward;
        }
        if motherlode > 0 {
            ore_rewards += (motherlode as u128 * deployed as u128 / winning_total as u128) as u64;
        }
    }

    (sol_rewards, ore_rewards)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytemuck::Zeroable;
    use steel::Pubkey;

    fn test_round(id: u64, rng: u64, sol: [u64; 25]) -> Round {
        let mut entropy = [0u8; 32];
        entropy[..8].copy_from_slice(&rng.to_le_bytes());
        Round {
            id,
            sol,
            mass: [0; 25],
            miners: [0; 25],
            entropy,
            closes_at: 0,
            motherlode: 0,
            rent_payer: Pubkey::default(),
            rewards: [7; 25],
            protocol_fee: 0,
            total_returned: 0,
            unique_miners: 0,
            winner: Pubkey::default(),
        }
    }

    /// Square 3 is split, and `rng` lands on that square without equaling 3.
    /// The rng is large enough that `is_split_reward(rng as usize)` is a
    /// different decision than `is_split_reward(3)`.
    fn split_on_square_3() -> (u64, u64) {
        for id in 0..10_000u64 {
            let round = test_round(id, 1, [0; 25]);
            if !round.is_split_reward(3) {
                continue;
            }
            let mask = round.distribution_mask();
            for step in 2..5_000u64 {
                let rng = 3 + 25 * step;
                let bit = (rng as u32) & 31;
                if bit >= 25 {
                    continue;
                }
                let buggy_split = mask & (1u32 << bit) == 0;
                if !buggy_split {
                    return (id, rng);
                }
            }
        }
        panic!("no round where square 3 is split and rng does not select that bit");
    }

    fn miner_on_3_and_1() -> Miner {
        let mut miner = Miner::zeroed();
        miner.sol[3] = 400;
        miner.sol[1] = 1_000;
        miner
    }

    fn round_sol() -> [u64; 25] {
        let mut sol = [0u64; 25];
        sol[3] = 1_000;
        sol[1] = 2_000;
        sol
    }

    #[test]
    fn split_bit_on_square_3_ignores_rng() {
        let (id, rng) = split_on_square_3();
        assert_ne!(rng, 3);
        assert_eq!(rng % 25, 3);
        assert!(rng >= 32, "rng as usize must not be the winning square");

        let round = test_round(id, rng, round_sol());
        assert!(round.is_split_reward(3));
        let miner = miner_on_3_and_1();
        let top_miner_reward = 1_000_000u64;

        let (sol_reward, ore_reward) =
            checkpoint_rewards(&round, &miner, 3, rng, top_miner_reward, 0);

        // Winning tile keeps the 1% admin fee and no protocol fee.
        // Losing tile pays 1% admin, then 10% protocol on the remainder.
        // 400 * 990 / 1000 + 1000 * 1782 / 2000 = 396 + 891.
        assert_eq!(sol_reward, 1_287);
        // Pro-rata split, not the full solo reward and not round.rewards.
        assert_eq!(ore_reward, top_miner_reward * 400 / 1_000);
        assert_ne!(ore_reward, top_miner_reward);
        assert_ne!(ore_reward, round.top_miner_reward());
    }

    #[test]
    fn motherlode_share_is_added_on_the_winning_square() {
        let (id, rng) = split_on_square_3();
        let round = test_round(id, rng, round_sol());
        let miner = miner_on_3_and_1();
        let top_miner_reward = 1_000_000u64;
        let motherlode = 250_000u64;

        let (_, ore_reward) =
            checkpoint_rewards(&round, &miner, 3, rng, top_miner_reward, motherlode);

        let split = top_miner_reward * 400 / 1_000;
        let motherlode_share = motherlode * 400 / 1_000;
        assert_eq!(ore_reward, split + motherlode_share);
    }

    #[test]
    fn motherlode_on_an_empty_winning_square_does_not_panic() {
        let (id, rng) = split_on_square_3();
        let round = test_round(id, rng, [0; 25]);
        let miner = Miner::zeroed();
        let (sol_reward, ore_reward) = checkpoint_rewards(&round, &miner, 3, rng, 1_000, 500);
        assert_eq!((sol_reward, ore_reward), (0, 0));
    }
}
