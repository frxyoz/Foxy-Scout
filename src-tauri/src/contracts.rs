use chrono::{Datelike, Duration, NaiveDate};
use serde_json::{json, Value};
fn u16_at(d: &[u8], p: usize) -> Option<u16> {
    Some(u16::from_le_bytes(d.get(p..p + 2)?.try_into().ok()?))
}
fn u32_at(d: &[u8], p: usize) -> Option<u32> {
    Some(u32::from_le_bytes(d.get(p..p + 4)?.try_into().ok()?))
}
pub fn wage_constant(fm_version: i32) -> f64 {
    if fm_version >= 27 {
        70.0777
    } else if fm_version >= 26 {
        70.2286
    } else {
        64.96525
    }
}
fn condition(kind: u16) -> Option<&'static str> {
    match kind {
        0 => Some("Minimum fee"),
        1 => Some("Relegation"),
        2 => Some("Non-promotion"),
        16 => Some("Foreign clubs"),
        17 => Some("Domestic higher division"),
        18 => Some("Domestic clubs"),
        _ => None,
    }
}
pub fn read_release_clauses(
    data: &[u8],
    anchor: usize,
    lo: usize,
    hi: usize,
    fm_version: i32,
) -> Option<Vec<Value>> {
    if fm_version != 24 || !(lo <= anchor && anchor < hi && hi <= data.len()) {
        return None;
    }
    let marker = [255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0];
    let start = lo.max(anchor.saturating_sub(600));
    let mut pos = anchor;
    while pos >= start + marker.len() {
        let at = data
            .get(start..pos)?
            .windows(marker.len())
            .rposition(|w| w == marker)
            .map(|v| v + start)?;
        pos = at;
        if at + 12 > anchor {
            continue;
        }
        let count = data[at + 11] as usize;
        let row_start = at + 12;
        if count > 64 || row_start + count * 8 > anchor {
            continue;
        }
        let mut rows = Vec::new();
        let mut valid = true;
        for i in 0..count {
            let p = row_start + i * 8;
            let amount = u32_at(data, p)?;
            let parameter = u16_at(data, p + 4)?;
            let kind = u16_at(data, p + 6)?;
            if kind > 0x3f {
                valid = false;
                break;
            }
            if let Some(label) = condition(kind) {
                if amount != 0 && amount != u32::MAX {
                    rows.push(json!({"kind":kind,"condition":label,"amount_raw":amount,"amount_usd":(amount as f64*wage_constant(24)/52.0).round_ties_even() as i64,"parameter":if parameter==u16::MAX{Value::Null}else{json!(parameter)}}));
                }
            }
        }
        if valid {
            return Some(rows);
        }
    }
    None
}
// FM24 terms header: gate u16=5 and type byte, then 16 bytes up to
// the clause table marker. The expiry date alone does not identify youth terms.
fn terms_type(data: &[u8], anchor: usize, lo: usize, hi: usize) -> Option<u8> {
    if !(lo <= anchor && anchor < hi && hi <= data.len()) { return None; }
    let marker = [255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0];
    let start = lo.max(anchor.saturating_sub(600));
    for relative in data.get(start..anchor)?.windows(11).enumerate().rev()
        .filter_map(|(i, bytes)| (bytes == marker).then_some(i)) {
        let at = start + relative;
        if at < lo + 19 || at + 12 > anchor { continue; }
        let count = data[at + 11] as usize;
        if count > 64 || at + 12 + count * 8 > anchor { continue; }
        if (0..count).any(|i| u16_at(data, at + 18 + i * 8).is_none_or(|k| k > 0x3f)) { continue; }
        if u16_at(data, at - 19) == Some(5) {
            return data.get(at - 17).copied().filter(|kind| *kind <= 4);
        }
    }
    None
}
fn terms_label(kind: u8) -> &'static str {
    match kind { 0 => "Part-time", 1 => "Full-time", 2 => "Amateur", 3 => "Youth", 4 => "Non-contract", _ => unreachable!() }
}
pub fn find_anchor(data: &[u8], lo: usize, hi: usize) -> Option<usize> {
    let tail = [3, 4, 0, 0, 0];
    if lo >= hi || hi > data.len() {
        return None;
    }
    for k in lo + 1..hi.saturating_sub(4) {
        if data.get(k..k + 5) != Some(tail.as_slice()) {
            continue;
        }
        let a = k - 1;
        if a + 48 > hi || data.get(a + 12..a + 14) != Some(&[0, 0]) {
            continue;
        }
        let day = u16_at(data, a + 26)?;
        let year = u16_at(data, a + 28)?;
        if (day == 2 && year == 1900) || ((1..=366).contains(&day) && (1990..=2200).contains(&year))
        {
            return Some(a);
        }
    }
    None
}
fn formatted(day: u16, year: u16) -> Option<String> {
    let date = NaiveDate::from_ymd_opt(year as i32, 1, 1)?
        .checked_add_signed(Duration::days(day as i64 - 1))?;
    if date.year() != year as i32 {
        return None;
    }
    Some(date.format("%d/%m/%Y").to_string())
}
pub fn read_contract(data: &[u8], anchor: usize, hi: usize, fm_version: i32) -> Value {
    let mut out = json!({"contract_offset":anchor,"contract_end":null,"contract_end_day":0,"contract_end_year":0,"contract_type":null,"contract_listing_flags":null,"wage":0,"wage_bonus":0,"wage_annual_usd":0,"contract_start_season":0,"release_clauses":read_release_clauses(data,anchor,anchor.saturating_sub(600),hi,fm_version)});
    let Some(day) = u16_at(data, anchor + 26) else {
        return out;
    };
    let Some(year) = u16_at(data, anchor + 28) else {
        return out;
    };
    out["contract_start_season"] = json!(u16_at(data, anchor + 10).unwrap_or(0));
    if day == 2 && year == 1900 {
        out["contract_type"] = json!("Month To Month")
    } else if (1..=366).contains(&day) {
        if let Some(s) = formatted(day, year) {
            out["contract_end"] = json!(s);
            out["contract_end_day"] = json!(day);
            out["contract_end_year"] = json!(year);
            out["contract_type"] = json!("Full Contract")
        }
    }
    // FM24's contract core starts at anchor + 14. Its listing bitfield is
    // core byte 23 (before the variable-length contract event ring).
    // Bits 0 and 1 indicate transfer and loan listings independently.
    // Layout cross-check: https://github.com/Napas/fm-mcp/blob/main/docs/format/contracts.md
    // Local FM24 bytes match that layout; an independent in-game comparison
    // of FM24 listing labels is still pending.
    if fm_version == 24 && !out["contract_type"].is_null() && anchor + 44 <= hi {
        if let Some(flags) = data.get(anchor + 37).filter(|b| **b != u8::MAX) {
            out["contract_listing_flags"] = json!(flags);
        }
    }
    let mut p = anchor + 44;
    let mut count = 0;
    while p < hi && data.get(p) == Some(&7) {
        p += 29;
        count += 1;
        if count > 400 {
            return out;
        }
    }
    if p + 41 <= hi {
        if let Some(wage) = u32_at(data, p + 37).filter(|w| *w > 0 && *w < 100_000_000) {
            out["wage"] = json!(wage);
            out["wage_annual_usd"] =
                json!((wage as f64 * wage_constant(fm_version)).round_ties_even() as i64);
            out["wage_bonus"] = json!(u32_at(data, p + 25).unwrap_or(0));
        }
    }
    out
}
// Secondary terms are a counted list of proposals and agreements, not another
// signed-employment header. The state precedes the terms by 18 bytes. In-game
// FM24 witnesses distinguish state 1 (unsigned renewal) from state 2 (agreed
// future professional terms); competing-club proposals use state 3. The Mathias Schrempf witness
// confirms state 4 also carries no agreed professional contract.
#[derive(Debug)]
struct SecondaryTerms {
    start: usize,
    end: usize,
    state: u8,
    kind: u8,
    selector: u32,
    expires: Option<NaiveDate>,
}
fn contract_date(data: &[u8], at: usize) -> Option<NaiveDate> {
    let day = u16_at(data, at)? & 511;
    let year = u16_at(data, at + 2)?;
    if !(1990..=2200).contains(&year) { return None; }
    let date = NaiveDate::from_ymd_opt(year as i32, 1, 1)?
        .checked_add_signed(Duration::days(day as i64 - 1))?;
    ((1..=366).contains(&day) && date.year() == year as i32).then_some(date)
}
fn registration_tag(data: &[u8], anchor: usize, hi: usize) -> Option<usize> {
    if anchor + 44 > hi || data.get(anchor + 1..anchor + 6)? != [3, 4, 0, 0, 0]
        || data.get(anchor + 12..anchor + 14)? != [0, 0] { return None; }
    let events = u32_at(data, anchor + 40)? as usize;
    if events > 400 { return None; }
    let tag = anchor + 64 + events * 29;
    if tag + 24 > hi || data.get(tag..tag + 4)? != [1, 0, 108, 7]
        || data.get(tag + 21..tag + 24)? != [1, 0, 0]
        || (0..events).any(|i| data.get(anchor + 44 + i * 29) != Some(&7)) {
        return None;
    }
    Some(tag)
}
fn secondary_terms(data: &[u8], marker: usize, lo: usize, hi: usize) -> Option<SecondaryTerms> {
    let start = marker.checked_sub(35)?;
    if start < lo || marker + 12 > hi
        || data.get(marker..marker + 11)? != [255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0]
        || !(1..=5).contains(data.get(start)?)
        || data.get(start + 16..start + 18)? != [0, 0] { return None; }
    let clauses = *data.get(marker + 11)? as usize;
    if clauses > 64 { return None; }
    let mut cursor = marker + 12 + clauses * 8;
    if cursor > hi || (0..clauses).any(|i| u16_at(data, marker + 18 + i * 8).is_none_or(|k| k > 0x3f)) {
        return None;
    }
    // Walk competition bonuses, award bonuses and their trailer to locate the
    // tail exactly. Searching for its byte signature alone can match a clause.
    let competitions = *data.get(cursor)? as usize;
    cursor += 1;
    if competitions > 64 || cursor + competitions * 31 > hi { return None; }
    for _ in 0..competitions {
        if data.get(cursor..cursor + 6)? != [1, 0, 1, 0, 108, 7] { return None; }
        cursor += 31;
    }
    let awards = *data.get(cursor)?;
    cursor += 1;
    match awards {
        0 => (),
        1 => {
            let count = u32_at(data, cursor)? as usize;
            cursor += 4;
            if count > 64 || cursor + count * 15 > hi { return None; }
            for _ in 0..count {
                if data.get(cursor..cursor + 2)? != [1, 0] { return None; }
                cursor += 15;
            }
        }
        _ => return None,
    }
    if cursor + 3 > hi || data.get(cursor..cursor + 3)? != [0, 0, 0] { return None; }
    let anchor = cursor + 3;
    let tag = registration_tag(data, anchor, hi)?;
    let selector = u32_at(data, tag + 5)?;
    // The item prefix holds an offer reference, not the registration team.
    if selector == 0 || u32_at(data, tag + 9)? == u32::MAX { return None; }
    let starts = contract_date(data, tag - 19)?;
    let expires = if u16_at(data, anchor + 26) == Some(2) && u16_at(data, anchor + 28) == Some(1900) {
        None
    } else { Some(contract_date(data, anchor + 26)?) };
    if expires.is_some_and(|end| starts > end) { return None; }
    Some(SecondaryTerms { start, end: tag + 24, state: data[start], kind: data[start + 18], selector, expires })
}
fn secondary_list(data: &[u8], lo: usize, hi: usize) -> Vec<SecondaryTerms> {
    if lo >= hi { return Vec::new(); }
    data[lo..hi].windows(11).enumerate()
        .filter_map(|(i, bytes)| (bytes == [255, 255, 255, 255, 255, 255, 255, 255, 0, 0, 0])
            .then(|| secondary_terms(data, lo + i, lo, hi)).flatten())
        .collect()
}
fn agreed_professional(terms: &SecondaryTerms, today: NaiveDate) -> Option<bool> {
    match terms.state {
        1 | 3 | 4 => Some(false),
        2 if terms.expires.is_some_and(|end| end < today) => Some(false),
        2 => match terms.kind { 0 | 1 => Some(true), 2..=4 => Some(false), _ => None },
        _ => None,
    }
}
fn short_registration_tag(data: &[u8], anchor: usize, hi: usize, owner: u32) -> Option<usize> {
    if anchor + 32 > hi || data.get(anchor..anchor + 6)? != [255, 3, 0, 0, 0, 0] { return None; }
    let events = u32_at(data, anchor + 28)? as usize;
    if events > 400 { return None; }
    let tag = anchor + 52 + events * 29;
    if tag + 24 > hi || data.get(tag..tag + 4)? != [1, 0, 108, 7]
        || u32_at(data, tag + 5)? != owner
        || data.get(tag + 21..tag + 24)? != [1, 0, 0]
        || (0..events).any(|i| data.get(anchor + 32 + i * 29) != Some(&7)) {
        return None;
    }
    contract_date(data, tag - 19)?;
    Some(tag)
}
fn proposal_vector(data: &[u8], tag: usize, hi: usize, owner: u32) -> Option<(usize, usize)> {
    if tag + 30 > hi { return None; }
    if data.get(tag + 24..tag + 28)? == [255; 4] {
        return Some((data[tag + 28] as usize, tag + 30));
    }
    // Extra registration links have the same owner but a shortened tail. They
    // are affiliations, not extra proposals. Their list delimiter is two FFs.
    if let Some(linked) = short_registration_tag(data, tag + 24, hi, owner) {
        if linked + 28 > hi || data.get(linked + 24..linked + 26)? != [255, 255] { return None; }
        return Some((data[linked + 26] as usize, linked + 28));
    }
    // Another FM24 affiliation wrapper has an explicit fixed prefix and a
    // 150-byte body, followed by the same owned registration. It ends in three
    // FF delimiter bytes. Do not accept variable or unrecognized wrappers.
    let block = tag + 24;
    let linked = block + 150;
    if linked + 29 > hi
        || data.get(block..block + 11)? != [1, 0, 0, 3, 240, 99, 1, 0, 108, 7, 1]
        || u32_at(data, tag + 150)? != 0
        || data.get(linked..linked + 4)? != [1, 0, 108, 7]
        || u32_at(data, linked + 5)? != owner
        || data.get(linked + 21..linked + 27)? != [1, 0, 0, 255, 255, 255] { return None; }
    contract_date(data, linked - 19)?;
    Some((data[linked + 27] as usize, linked + 29))
}
fn professional_status(data: &[u8], anchor: usize, kind: u8, hi: usize, today: NaiveDate) -> Option<bool> {
    let current_live = contract_date(data, anchor + 26).is_some_and(|end| end >= today)
        || (u16_at(data, anchor + 26) == Some(2) && u16_at(data, anchor + 28) == Some(1900));
    if kind <= 1 && current_live { return Some(true); }
    let tag = registration_tag(data, anchor, hi)?;
    let selector = u32_at(data, tag + 5)?;
    if selector == 0 { return None; }
    // This count is one byte. With an empty list the following byte belongs to
    // the next field and is commonly nonzero, so reading a u16 invents entries.
    let (count, start) = proposal_vector(data, tag, hi, selector)?;
    let terms = secondary_list(data, start, hi);
    if terms.len() != count || (count > 0 && terms[0].start != start)
        || terms.iter().any(|entry| entry.selector != selector)
        || terms.windows(2).any(|pair| pair[0].end > pair[1].start) { return None; }
    let mut known = true;
    for entry in &terms {
        match agreed_professional(entry, today) {
            Some(true) => return Some(true),
            Some(false) => (),
            None => known = false,
        }
    }
    known.then_some(false)
}
pub fn extract_contracts_v2(data: &[u8], records: &mut [Value], fm_version: i32, game_year: i32) {
    let date = NaiveDate::from_ymd_opt(game_year, 1, 1).expect("valid game year");
    extract_contracts_at_date(data, records, fm_version, date);
}
pub fn extract_contracts_at_date(data: &[u8], records: &mut [Value], fm_version: i32, today: NaiveDate) {
    let size = if fm_version >= 26 { 106 } else { 105 };
    let club_off = if fm_version >= 26 { 16 } else { 15 };
    let mut offsets: Vec<usize> = records
        .iter()
        .filter_map(|r| r["offset"].as_u64().map(|v| v as usize))
        .collect();
    offsets.sort_unstable();
    for rec in records {
        for (k,v)in json!({"release_clauses":null,"contract_end":null,"contract_end_day":0,"contract_end_year":0,"contract_type":null,"contract_offset":null,"contract_listing_flags":null,"contract_start_season":0,"wage":0,"wage_annual_usd":0,"wage_bonus":0,"signed":null,"contract_terms":null,"professional_contract_signed":null}).as_object().unwrap(){rec[k]=v.clone()}
        let off = rec["offset"].as_u64().unwrap_or(0) as usize;
        if off + size >= data.len() {
            continue;
        }
        let unregistered = u32_at(data, off + club_off) == Some(u32::MAX);
        if unregistered {
            rec["contract_type"] = json!("None");
            rec["contract_terms"] = json!("None");
        }
        let j = offsets.partition_point(|v| *v <= off);
        let next = offsets.get(j).copied().unwrap_or(off + 4000);
        let hi = next.min(off + 16000).min(data.len().saturating_sub(48));
        let lo = off + size;
        if hi <= lo {
            continue;
        }
        // Long FM24 histories can push the contract beyond the normal scan.
        // The preceding person header carries the previous sequential index.
        // Never borrow a nearby person's contract when a boundary is missing.
        let mut limit = hi;
        let anchor = find_anchor(data, lo, hi).or_else(|| {
            if fm_version != 24 || unregistered { return None; }
            let owner = u32_at(data, off.checked_sub(19)?)?.checked_add(1)?;
            let team = u32_at(data, off + club_off)?;
            let end = rec["obj_end"].as_u64().filter(|&n| n > 0)
                .map_or(data.len(), |n| n as usize);
            limit = offsets.get(j).copied().unwrap_or(data.len())
                .min(end).min(off + 65_536).min(data.len());
            let mut cursor = hi.saturating_sub(47).max(lo);
            while let Some(candidate) = find_anchor(data, cursor, limit) {
                if let Some(tag) = registration_tag(data, candidate, limit) {
                    if u32_at(data, tag + 5) == Some(owner) && u32_at(data, tag + 9) == Some(team) {
                        return Some(candidate);
                    }
                }
                cursor = candidate + 1;
            }
            None
        });
        if let Some(anchor) = anchor {
            let hi = limit;
            let out = read_contract(data, anchor, hi, fm_version);
            if !unregistered {
                for (k, v) in out.as_object().unwrap() { rec[k] = v.clone() }
            }
            let clause_hi = rec["obj_end"]
                .as_u64()
                .filter(|v| *v > 0)
                .map(|v| v as usize)
                .unwrap_or(hi)
                .min(hi);
            if !unregistered {
                rec["release_clauses"] = json!(read_release_clauses(data, anchor, lo, clause_hi, fm_version));
            }
            if fm_version == 24 && unregistered {
                // An unregistered player can already have agreed a future deal.
                // Positive evidence from an owned, well-formed agreement is enough;
                // an unreadable contract-shaped block must never become false.
                if let Some(tag) = registration_tag(data, anchor, clause_hi) {
                    let owner = u32_at(data, tag + 5);
                    if secondary_list(data, lo, clause_hi).iter().any(|entry|
                        Some(entry.selector) == owner && agreed_professional(entry, today) == Some(true)) {
                        rec["professional_contract_signed"] = json!(true);
                    }
                }
            } else if fm_version == 24 {
                if let Some(kind) = terms_type(data, anchor, lo, clause_hi) {
                    rec["contract_terms"] = json!(terms_label(kind));
                    rec["professional_contract_signed"] = json!(professional_status(data, anchor, kind, clause_hi, today));
                }
            }
        } else if unregistered {
            rec["professional_contract_signed"] = json!(false);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn terms_fixture(data: &mut [u8], anchor: usize, kind: u8) {
        data[anchor - 36..anchor - 34].copy_from_slice(&5u16.to_le_bytes());
        data[anchor - 34] = kind;
        data[anchor - 17..anchor - 9].fill(255);
        data[anchor..anchor + 6].copy_from_slice(&[255, 3, 4, 0, 0, 0]);
        data[anchor + 26..anchor + 28].copy_from_slice(&182u16.to_le_bytes());
        data[anchor + 28..anchor + 30].copy_from_slice(&2035u16.to_le_bytes());
    }
    fn registration_fixture(data: &mut [u8], anchor: usize, selector: u32, team: u32) -> usize {
        let tag = anchor + 64;
        data[tag - 19..tag - 17].copy_from_slice(&194u16.to_le_bytes());
        data[tag - 17..tag - 15].copy_from_slice(&2034u16.to_le_bytes());
        data[tag..tag + 4].copy_from_slice(&[1, 0, 108, 7]);
        data[tag + 5..tag + 9].copy_from_slice(&selector.to_le_bytes());
        data[tag + 9..tag + 13].copy_from_slice(&team.to_le_bytes());
        data[tag + 17..tag + 21].copy_from_slice(&55u32.to_le_bytes());
        data[tag + 21..tag + 24].copy_from_slice(&[1, 0, 0]);
        tag
    }
    #[test]
    fn long_history_requires_matching_person_and_club() {
        let mut data = vec![0; 26000];
        data[81..85].copy_from_slice(&41u32.to_le_bytes());
        data[115..119].copy_from_slice(&9u32.to_le_bytes());
        for (at, owner, team) in [(19000, 43, 9), (20000, 42, 8), (22000, 42, 9)] {
            terms_fixture(&mut data, at, 1);
            registration_fixture(&mut data, at, owner, team);
        }
        let mut rows = [json!({"offset":100}), json!({"offset":25000})];
        extract_contracts_v2(&data, &mut rows, 24, 2034);
        assert_eq!(rows[0]["contract_offset"], 22000);
        assert_eq!(rows[0]["wage"], 55);
        rows[0]["obj_end"] = json!(21500);
        extract_contracts_v2(&data, &mut rows, 24, 2034);
        assert!(rows[0]["contract_offset"].is_null());
    }

    fn youth_fixture() -> (Vec<u8>, Vec<Value>, usize) {
        let mut data = vec![0; 1000];
        data[15..19].copy_from_slice(&7u32.to_le_bytes());
        terms_fixture(&mut data, 200, 3);
        let tag = registration_fixture(&mut data, 200, 42, 7);
        data[tag + 24..tag + 28].fill(255);
        let records = vec![json!({"offset":0,"obj_end":950})];
        (data, records, tag + 30)
    }
    fn secondary_fixture(data: &mut [u8], start: usize, state: u8, kind: u8, team: u32) -> usize {
        data[start] = state;
        data[start + 1] = u8::from(state == 2);
        data[start + 2..start + 6].copy_from_slice(&team.to_le_bytes());
        data[start + 6..start + 10].copy_from_slice(&(-9_999_999i32).to_le_bytes());
        data[start + 18] = kind;
        let marker = start + 35;
        data[marker..marker + 8].fill(255);
        data[marker + 11] = 2;
        for (index, code) in [0x20u16, 0x26].iter().enumerate() {
            let p = marker + 12 + index * 8;
            data[p..p + 4].copy_from_slice(&150u32.to_le_bytes());
            data[p + 4..p + 6].fill(255);
            data[p + 6..p + 8].copy_from_slice(&code.to_le_bytes());
        }
        let anchor = marker + 12 + 16 + 5;
        data[anchor..anchor + 6].copy_from_slice(&[255, 3, 4, 0, 0, 0]);
        data[anchor + 26..anchor + 28].copy_from_slice(&181u16.to_le_bytes());
        data[anchor + 28..anchor + 30].copy_from_slice(&2037u16.to_le_bytes());
        let tag = registration_fixture(data, anchor, 42, if team == u32::MAX { 7 } else { team });
        tag + 24
    }
    #[test]
    fn youth_terms_distinguish_unsigned_proposals_and_agreed_professional_terms() {
        let (mut data, mut records, start) = youth_fixture();
        data[start - 2..start].copy_from_slice(&1u16.to_le_bytes());
        secondary_fixture(&mut data, start, 1, 1, u32::MAX);
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["contract_terms"], "Youth");
        assert_eq!(records[0]["professional_contract_signed"], false);
        // The same professional terms are signed only after the saved state changes.
        data[start] = 2;
        data[start + 1] = 1;
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["professional_contract_signed"], true);
        data[start] = 3; // Another club's unsigned proposal is not an agreement.
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["professional_contract_signed"], false);
    }
    #[test]
    fn youth_terms_require_complete_owned_vectors_and_supported_states() {
        let (mut data, mut records, start) = youth_fixture();
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["professional_contract_signed"], false);
        data[start - 2..start].copy_from_slice(&1u16.to_le_bytes());
        let end = secondary_fixture(&mut data, start, 2, 1, 99);
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["professional_contract_signed"], true);
        data[start] = 4;
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["professional_contract_signed"], false);
        data[start] = 5; // A future, unsupported state must remain unknown.
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert!(records[0]["professional_contract_signed"].is_null());
        data[start] = 2;
        data[end - 19..end - 15].copy_from_slice(&999u32.to_le_bytes());
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert!(records[0]["professional_contract_signed"].is_null());
        data[end - 19..end - 15].copy_from_slice(&42u32.to_le_bytes());
        data[start - 2..start].copy_from_slice(&2u16.to_le_bytes());
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert!(records[0]["professional_contract_signed"].is_null());
        data[start - 2..start].copy_from_slice(&1u16.to_le_bytes());
        records[0]["obj_end"] = json!(end - 1);
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert!(records[0]["professional_contract_signed"].is_null());
    }
    #[test]
    fn secondary_terms_walk_bonus_lists_and_contract_events() {
        let (mut data, mut records, start) = youth_fixture();
        data[start - 2] = 1;
        secondary_fixture(&mut data, start, 2, 1, 99);
        let competition_at = start + 35 + 12 + 16;
        data[competition_at] = 1;
        let mut competition = vec![0; 31];
        competition[..6].copy_from_slice(&[1, 0, 1, 0, 108, 7]);
        data.splice(competition_at + 1..competition_at + 1, competition);
        let award_at = competition_at + 32;
        data[award_at] = 1;
        let mut award = vec![0; 19];
        award[..4].copy_from_slice(&1u32.to_le_bytes());
        award[4..6].copy_from_slice(&[1, 0]);
        data.splice(award_at + 1..award_at + 1, award);
        let anchor = start + 35 + 12 + 16 + 5 + 50;
        data[anchor + 40..anchor + 44].copy_from_slice(&1u32.to_le_bytes());
        let mut event = vec![0; 29];
        event[0] = 7;
        data.splice(anchor + 44..anchor + 44, event);
        records[0]["obj_end"] = json!(1029);
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["professional_contract_signed"], true);
        data[award_at + 5] = 0; // Invalid award framing must not be guessed through.
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert!(records[0]["professional_contract_signed"].is_null());
    }
    #[test]
    fn agreed_terms_respect_expiry_and_do_not_equate_amateur_with_professional() {
        let (mut data, mut records, start) = youth_fixture();
        data[start - 2] = 1;
        let end = secondary_fixture(&mut data, start, 2, 2, 99);
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["professional_contract_signed"], false);
        data[start + 18] = 1;
        let anchor = end - 24 - 64;
        data[anchor + 26..anchor + 28].copy_from_slice(&194u16.to_le_bytes());
        data[anchor + 28..anchor + 30].copy_from_slice(&2034u16.to_le_bytes());
        extract_contracts_at_date(&data, &mut records, 24, NaiveDate::from_ymd_opt(2034, 7, 13).unwrap());
        assert_eq!(records[0]["professional_contract_signed"], true);
        extract_contracts_at_date(&data, &mut records, 24, NaiveDate::from_ymd_opt(2034, 7, 14).unwrap());
        assert_eq!(records[0]["professional_contract_signed"], false);
    }
    #[test]
    fn empty_list_count_is_a_byte_and_professional_agreements_can_start_while_unregistered() {
        let (mut data, mut records, start) = youth_fixture();
        data[start - 1] = 5; // Next field following a zero-length list.
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["professional_contract_signed"], false);
        data[15..19].fill(255);
        secondary_fixture(&mut data, start, 2, 1, 99);
        extract_contracts_v2(&data, &mut records, 24, 2034);
        assert_eq!(records[0]["contract_terms"], "None");
        assert!(records[0]["release_clauses"].is_null());
        assert_eq!(records[0]["wage"], 0);
        assert_eq!(records[0]["professional_contract_signed"], true);
    }
    #[test]
    fn extra_current_registrations_have_explicit_owned_list_delimiters() {
        for long in [false, true] {
            let (mut data, mut records, _) = youth_fixture();
            let current_tag = 264;
            let block = current_tag + 24;
            let linked = if long {
                data[block..block + 11].copy_from_slice(&[1, 0, 0, 3, 240, 99, 1, 0, 108, 7, 1]);
                block + 150
            } else {
                data[block..block + 6].copy_from_slice(&[255, 3, 0, 0, 0, 0]);
                block + 52
            };
            registration_fixture(&mut data, linked - 64, 42, 8);
            let delimiter = if long { 3 } else { 2 };
            data[linked + 24..linked + 24 + delimiter].fill(255);
            let count = linked + 24 + delimiter;
            data[count] = 1;
            let start = count + 2;
            secondary_fixture(&mut data, start, 2, 1, u32::MAX);
            extract_contracts_v2(&data, &mut records, 24, 2034);
            assert_eq!(records[0]["professional_contract_signed"], true, "long={long}");
            data[start] = 1;
            extract_contracts_v2(&data, &mut records, 24, 2034);
            assert_eq!(records[0]["professional_contract_signed"], false, "long={long}");
            data[linked + 5..linked + 9].copy_from_slice(&99u32.to_le_bytes());
            extract_contracts_v2(&data, &mut records, 24, 2034);
            assert!(records[0]["professional_contract_signed"].is_null());
        }
    }
    #[test]
    fn fm24_contract_listing_flags_are_before_the_event_ring() {
        // Local FM24 contract prefixes covering low flag bits 0, 1, 2, 3.
        // These check extraction, not independent in-game label verification.
        for (hex, flags) in [
            ("ff030400000000000000f007000000000000ffffffffffffffff6e01f007c12cea0701010300000000000000", 0),
            ("ff030400000000000000ee07000080730000ffffffffffffffffb600f007a800e6071616030107000a000000", 1),
            ("ff030400000007000000ee0700002d000000d80500000c180000b600f0075700e807070e0a02000503000000", 2),
            ("ff030400000004030000ed070000a0060000ffffffffffffffffb600f007e72eec0716160703050304000000", 3),
        ] {
            let bytes: Vec<u8> = (0..hex.len()).step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
            let result = read_contract(&bytes, 0, bytes.len(), 24);
            assert_eq!(result["contract_listing_flags"], flags);
            assert!(read_contract(&bytes, 0, 37, 24)["contract_listing_flags"].is_null());
            assert!(read_contract(&bytes, 0, bytes.len(), 26)["contract_listing_flags"].is_null());
        }
        let bytes = vec![0; 44];
        assert!(read_contract(&bytes, 0, bytes.len(), 24)["contract_listing_flags"].is_null());
    }
    #[test]
    fn clauses_exclude_bonus() {
        let mut d = vec![0; 105];
        d.extend([255; 8]);
        d.extend([0; 3]);
        d.push(2);
        for (v, k) in [(1200u32, 0x26u16), (10_000_000, 0)] {
            d.extend(v.to_le_bytes());
            d.extend(u16::MAX.to_le_bytes());
            d.extend(k.to_le_bytes())
        }
        d.extend([0; 7]);
        let anchor = d.len();
        d.extend([0; 76]);
        let r = read_release_clauses(&d, anchor, 105, d.len(), 24).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0]["amount_raw"], 10_000_000);
        assert!(read_release_clauses(&d, anchor, anchor, d.len(), 24).is_none());
    }
    #[test]
    fn leap_dates() {
        assert_eq!(formatted(366, 2032).as_deref(), Some("31/12/2032"));
        assert_eq!(formatted(366, 2031), None);
    }
}
/// Original reader's compatibility fallback for saves with few structural headers.
pub fn legacy_fallback(data: &[u8], records: &mut [Value], fm_version: i32, game_year: i32) {
    let yr_lo = 2020.max(game_year - 5);
    let yr_hi = 2050.max(game_year + 15);
    let record_size = if fm_version >= 26 { 106 } else { 105 };
    for rec in records {
        rec["contract_end"] = Value::Null;
        rec["contract_end_year"] = json!(0);
        rec["contract_end_day"] = json!(0);
        let off = rec["offset"].as_u64().unwrap_or(0) as usize;
        let end = (off + 5000).min(data.len().saturating_sub(12));
        if off < end {
            for idx in off..end.saturating_sub(11) {
                if data.get(idx..idx + 8) != Some(&[255; 8]) {
                    continue;
                }
                let day = u16_at(data, idx + 8).unwrap_or(0);
                let year = u16_at(data, idx + 10).unwrap_or(0);
                if (1..=366).contains(&day) && (yr_lo..=yr_hi).contains(&(year as i32)) {
                    if let Some(dt) = NaiveDate::from_ymd_opt(year as i32, 1, 1)
                        .and_then(|d| d.checked_add_signed(Duration::days(day as i64 - 1)))
                    {
                        rec["contract_end"] = json!(dt.format("%d/%m/%Y").to_string());
                        rec["contract_end_year"] = json!(year);
                        rec["contract_end_day"] = json!(day);
                        break;
                    }
                }
            }
        }
        rec["wage"] = json!(0);
        rec["wage_bonus"] = json!(0);
        rec["signed"] = Value::Null;
        let start = off + record_size;
        let end = (start + 5000).min(data.len().saturating_sub(70));
        if start >= end {
            continue;
        }
        let ce_day = rec["contract_end_day"].as_i64().unwrap_or(0);
        let ce_year = rec["contract_end_year"].as_i64().unwrap_or(0);
        let ce_ord = ce_year * 366 + ce_day;
        let mut best: Option<(i64, u32, u32, Value)> = None;
        for idx in start..end.saturating_sub(70) {
            if data.get(idx..idx + 8) != Some(&[255; 8])
                || data.get(idx + 46..idx + 50) != Some(&[1, 0, 108, 7])
            {
                continue;
            }
            let day = u16_at(data, idx + 8).unwrap_or(0);
            let year = u16_at(data, idx + 10).unwrap_or(0);
            if !(1..=366).contains(&day) || !(yr_lo..=yr_hi).contains(&(year as i32)) {
                continue;
            }
            let wage = u32_at(data, idx + 63).unwrap_or(0);
            if wage < 100 {
                continue;
            }
            let bonus = u32_at(data, idx + 51).unwrap_or(0);
            let sd = u16_at(data, idx + 12).unwrap_or(0);
            let sy = u16_at(data, idx + 14).unwrap_or(0);
            let signed = if (1..=366).contains(&sd) && (2000..=yr_hi).contains(&(sy as i32)) {
                NaiveDate::from_ymd_opt(sy as i32, 1, 1)
                    .and_then(|d| d.checked_add_signed(Duration::days(sd as i64 - 1)))
                    .map(|dt| json!(dt.format("%d/%m/%Y").to_string()))
                    .unwrap_or(Value::Null)
            } else {
                Value::Null
            };
            let dist = if ce_day != 0 && ce_year != 0 {
                (year as i64 * 366 + day as i64 - ce_ord).abs()
            } else {
                0
            };
            if best.as_ref().is_none_or(|b| dist < b.0) {
                best = Some((dist, wage, bonus, signed));
            }
        }
        if let Some((_, wage, bonus, signed)) = best {
            rec["wage"] = json!(wage);
            rec["wage_bonus"] = json!(bonus);
            rec["signed"] = signed;
        }
    }
}
