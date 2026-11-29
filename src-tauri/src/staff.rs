//! Staff sheets use distinct validation and scaling from player attributes.
use crate::{
    names::NameMap,
    parser::{apply_name, build_name_index, number, u16_at, Boundary},
};
use chrono::{Datelike, NaiveDate};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
const SLOTS: [(usize, &str); 23] = [
    (4, "Level of Discipline"),
    (12, "Working With Youngsters"),
    (13, "Determination"),
    (27, "GK Shot Stopping"),
    (28, "Judging Player Ability"),
    (29, "Judging Player Potential"),
    (30, "Man Management"),
    (31, "Motivating"),
    (32, "Physiotherapy"),
    (33, "Tactical Knowledge"),
    (34, "Attacking"),
    (35, "Defending"),
    (36, "Fitness"),
    (37, "Mental"),
    (38, "Technical"),
    (39, "Tactical"),
    (41, "GK Handling"),
    (42, "GK Distribution"),
    (44, "Analysing Data"),
    (47, "Sports Science"),
    (49, "Negotiating"),
    (50, "Judging Staff Ability"),
    (51, "Set Pieces"),
];
// Job codes are separate from the tactical preference bytes in the ability sheet.
fn job_name(code: u8) -> Option<&'static str> {
    Some(match code {
        0 => "No current role", 2 => "Coach", 4 => "Chairperson", 6 => "Director", 8 => "Managing Director",
        10 => "Director of Football", 12 => "Physio", 14 => "Scout", 16 => "Manager",
        20 => "Assistant Manager", 22 => "Set Piece Coach", 26 => "Fitness Coach",
        34 => "Goalkeeping Coach", 38 => "Chief Doctor", 40 => "Head of Sports Science",
        44 => "Chief Scout", 46 => "Doctor", 48 => "Sports Scientist", 50 => "Head Physio",
        58 => "Recruitment Analyst", 60 => "Performance Analyst", 62 => "Head Performance Analyst",
        64 => "Head of Youth Development", 66 => "Owner", 70 => "President",
        86 => "Loan Manager", 88 => "Technical Director", _ => return None,
    })
}
const JOB_RATINGS: [(usize, &str); 14] = [
    (1, "Manager"), (2, "Assistant Manager"), (3, "Coach"), (4, "Physio"),
    (5, "Scout"), (6, "Goalkeeping Coach"), (7, "Fitness Coach"),
    (9, "Director of Football"), (10, "Head of Youth Development"),
    (11, "Loan Manager"), (12, "Technical Director"), (13, "Chief Data Analyst"),
    (14, "Sports Scientist"), (15, "Set Piece Coach"),
];
fn read_jobs(d: &[u8], sheet: &mut Value, end: usize) {
    let start = number(sheet, "offset");
    let base = number(sheet, "sheet_offset");
    sheet["Role"] = Value::Null;
    sheet["PreferredRoles"] = Value::Null;
    for (_, name) in JOB_RATINGS { sheet[format!("RolePreference_{name}")] = Value::Null; }
    // FM24 staff prefix: dated employment marker followed by the current job.
    // The next byte is a separate job field and need not be ff.
    if base + 98 <= end && d.get(base + 92..base + 96) == Some(&[1, 0, 108, 7]) {
        let code = d[base + 96];
        sheet["Role"] = json!(job_name(code).map(str::to_owned).unwrap_or_else(|| format!("Role #{code}")));
    }
    // The 16-byte job-rating block is framed by zero padding, a date, a zero
    // byte and two null-date markers. Reject ambiguous or malformed blocks.
    // Layout reference: fmsave/readers/staff.py::_read_job_ratings. FM24 local
    // records retain the same framing and named slots; slot 8 remains unnamed.
    let candidates: Vec<_> = (start..end.saturating_sub(32)).filter(|&at| {
        d.get(at + 16..at + 20) == Some(&[0; 4])
            && d.get(at + 24) == Some(&0)
            && d.get(at + 25..at + 33) == Some(&[1, 0, 108, 7, 1, 0, 108, 7])
            && d[at..at + 16].iter().all(|v| *v <= 20)
    }).collect();
    if let [at] = candidates.as_slice() {
        let mut preferred = Vec::new();
        for (slot, name) in JOB_RATINGS {
            let rating = d[at + slot];
            sheet[format!("RolePreference_{name}")] = json!(rating);
            if rating >= 15 { preferred.push(name); }
        }
        sheet["PreferredRoles"] = json!(preferred.join(", "));
    }
}
pub fn read_staff_sheet(d: &[u8], start: usize, end: usize) -> Option<Value> {
    if end < 68 || start > end - 68 {
        return None;
    }
    let mut candidates = Vec::new();
    for p in start..=(start + 140).min(end - 68) {
        let home = u16_at(d, p)?;
        let current = u16_at(d, p + 2)?;
        let world = u16_at(d, p + 4)?;
        let ca = u16_at(d, p + 6)?;
        let pa = u16_at(d, p + 8)?;
        if home > 10000
            || current > 10000
            || world > 10000
            || !(1..=200).contains(&ca)
            || pa < ca
            || pa > 200
        {
            continue;
        }
        let raw = d.get(p + 16..p + 68)?;
        if !raw.iter().all(|v| (1..=100).contains(v))
            || raw[..26]
                .iter()
                .enumerate()
                .any(|(i, v)| i != 13 && *v > 20)
        {
            continue;
        }
        let attrs: SizedMap = SLOTS
            .iter()
            .map(|(i, k)| {
                (
                    (*k).into(),
                    json!(if *i >= 26 || *i == 13 {
                        ((raw[*i] + 2) / 5).clamp(1, 20)
                    } else {
                        raw[*i]
                    }),
                )
            })
            .collect();
        candidates.push(
            json!({"ca":ca,"pa":pa,"reputation":(world+25)/50,"attributes":attrs,"sheet_offset":p}),
        );
    }
    if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    }
}
type SizedMap = serde_json::Map<String, Value>;
pub fn extract_staff_records(
    d: &[u8],
    players: &[Value],
    first: &NameMap,
    sur: &NameMap,
    date: NaiveDate,
    sites: &[Boundary],
) -> Vec<Value> {
    if sites.len() < 2 {
        return Vec::new();
    }
    let heads: HashSet<usize> = players.iter().map(|r| number(r, "offset")).collect();
    let index = build_name_index(d, first, sur, date.year());
    let mut by_object: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, n) in index.iter().enumerate() {
        let k = sites.partition_point(|s| s.site <= n.offset);
        if k > 0 && k < sites.len() {
            by_object.entry(k - 1).or_default().push(i);
        }
    }
    let mut keys: Vec<_> = by_object.keys().copied().collect();
    keys.sort();
    let mut result = Vec::new();
    for k in keys {
        let names = &by_object[&k];
        if sites[k + 1].index.checked_sub(sites[k].index) != Some(1)
            || heads.contains(&(sites[k].site + 15))
        {
            continue;
        }
        let start = sites[k].site + 9;
        let end = sites[k + 1].site.saturating_sub(16);
        if !(100..=20000).contains(&end.saturating_sub(start)) || names.len() != 1 {
            continue;
        }
        let Some(mut sheet) = read_staff_sheet(d, start, end.min(index[names[0]].offset)) else {
            continue;
        };
        sheet["offset"] = json!(start);
        sheet["obj_end"] = json!(end);
        sheet["uid"] = json!(sites[k + 1].id);
        read_jobs(d, &mut sheet, end);
        apply_name(&mut sheet, &index[names[0]], date.year());
        if let Some(born) = NaiveDate::from_ymd_opt(
            number(&sheet, "birth_year") as i32,
            number(&sheet, "birth_month") as u32,
            number(&sheet, "birth_day") as u32,
        ) {
            let age = date.year()
                - born.year()
                - i32::from((date.month(), date.day()) < (born.month(), born.day()));
            if (16..=100).contains(&age) {
                sheet["age"] = json!(age);
                result.push(sheet)
            }
        }
    }
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reads_current_job_and_framed_preferences_without_inventing_missing_roles() {
        let mut data = vec![0; 300];
        data[94..100].copy_from_slice(&[1, 0, 108, 7, 34, 255]);
        let at = 140;
        // FM24 Paolo Orlandoni rating block: GK coach 20, coach 10.
        data[at..at + 16].copy_from_slice(&[1,1,3,10,1,4,20,1,1,1,1,2,1,1,1,1]);
        data[at + 25..at + 33].copy_from_slice(&[1,0,108,7,1,0,108,7]);
        let mut sheet = json!({"offset":0,"sheet_offset":2});
        read_jobs(&data, &mut sheet, 300);
        assert_eq!(sheet["Role"], "Goalkeeping Coach");
        assert_eq!(sheet["RolePreference_Goalkeeping Coach"], 20);
        assert_eq!(sheet["PreferredRoles"], "Goalkeeping Coach");
        data[at + 16] = 1;
        data[94] = 0;
        read_jobs(&data, &mut sheet, 300);
        assert!(sheet["Role"].is_null());
        assert!(sheet["RolePreference_Goalkeeping Coach"].is_null());
        assert!(sheet["PreferredRoles"].is_null());
    }
    #[test]
    fn invalid_sheet() {
        assert!(read_staff_sheet(&[0; 100], 0, 100).is_none());
        assert!(read_staff_sheet(&[], 0, 0).is_none());
    }
}
