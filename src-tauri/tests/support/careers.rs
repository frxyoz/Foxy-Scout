use super::Candidate;

/// Returns a deterministic fictional six-slot recruitment pool of eight players.
///
/// Money values are USD cents. Slots represent: 0=GK, 1=CB, 2=DM, 3=CM, 4=W, 5=ST.
/// Player 107 is versatile across slots 1..=4, while specialists provide alternatives.
pub(super) fn tiny_career() -> Vec<Candidate> {
    vec![
        Candidate {
            id: 101,
            fee: Some(8_000_000_00),
            weekly: Some(30_000_00),
            trained: Some(true),
            scores: vec![Some(80), None, None, None, None, None],
        },
        Candidate {
            id: 102,
            fee: Some(12_000_000_00),
            weekly: Some(40_000_00),
            trained: Some(false),
            scores: vec![None, Some(85), None, None, None, None],
        },
        Candidate {
            id: 103,
            fee: Some(22_000_000_00),
            weekly: Some(80_000_00),
            trained: Some(false),
            scores: vec![None, None, Some(95), None, None, None],
        },
        Candidate {
            id: 104,
            fee: Some(10_000_000_00),
            weekly: Some(35_000_00),
            trained: Some(true),
            scores: vec![None, None, Some(82), None, None, None],
        },
        Candidate {
            id: 105,
            fee: Some(10_000_000_00),
            weekly: Some(40_000_00),
            trained: Some(false),
            scores: vec![None, None, None, Some(84), None, None],
        },
        Candidate {
            id: 106,
            fee: Some(9_000_000_00),
            weekly: Some(35_000_00),
            trained: Some(false),
            scores: vec![None, None, None, None, Some(81), None],
        },
        Candidate {
            id: 107,
            fee: Some(11_000_000_00),
            weekly: Some(45_000_00),
            trained: Some(true),
            scores: vec![None, Some(88), Some(86), Some(89), Some(83), None],
        },
        Candidate {
            id: 108,
            fee: Some(10_000_000_00),
            weekly: Some(45_000_00),
            trained: None,
            scores: vec![None, None, None, None, None, Some(87)],
        },
    ]
}
