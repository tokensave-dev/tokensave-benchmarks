use std::fs;
use std::path::Path;

use super::*;

/// Native and TokenSave trials of one repetition, as (cost, passed).
fn pair(native: (f64, bool), tokensave: (f64, bool)) -> Pair {
    [trial(native), trial(tokensave)]
}

fn trial((cost, passed): (f64, bool)) -> Trial {
    Trial {
        cost,
        passed,
        seconds: 0.0,
    }
}

#[test]
fn each_task_counts_once_whatever_its_number_of_pairs() {
    let one_pair = vec![pair((1.0, true), (2.0, true))];
    let four_pairs = vec![pair((3.0, true), (1.0, false)); 4];

    let totals = totals(&[one_pair, four_pairs]);

    assert_eq!(totals.cost, [4.0, 3.0]);
    assert_eq!(totals.correct, [2.0, 1.0]);
    assert_eq!(totals.cost_ratio(), 0.75);
    assert_eq!(totals.correct_difference(), -1.0);
    assert_eq!(totals.cost_per_correct_ratio(), Some(1.5));
}

#[test]
fn cost_per_correct_answer_is_unknown_without_a_correct_answer() {
    let never_right = vec![pair((1.0, true), (1.0, false))];

    assert_eq!(totals(&[never_right]).cost_per_correct_ratio(), None);
}

/// The numbers of the last `cells` cells of a Markdown row, in order. `−` is the
/// minus sign of the page.
fn numbers(row: &str, cells: usize) -> Vec<f64> {
    let row: Vec<&str> = row.trim_end_matches('|').split('|').collect();
    row[row.len() - cells..]
        .iter()
        .flat_map(|cell| {
            cell.replace('−', "-")
                .split(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-'))
                .filter_map(|word| word.parse().ok())
                .collect::<Vec<f64>>()
        })
        .collect()
}

fn row<'a>(page: &'a str, start: &str) -> &'a str {
    page.lines()
        .find(|line| line.starts_with(start))
        .unwrap_or_else(|| panic!("the page has no row that starts with {start:?}"))
}

/// How far a printed number may be from the calculated one. A bootstrap bound
/// depends on the random draws, so it may differ by one in its last printed digit.
const EXACT: f64 = 1e-9;
const HUNDREDTH: f64 = 0.0101;
const TENTH: f64 = 0.1001;

fn assert_row(
    page: &str,
    generated: &str,
    start: &str,
    cells: usize,
    bootstrap: &[usize],
    tolerance: f64,
) {
    let printed = numbers(row(page, start), cells);
    let current = numbers(row(generated, start), cells);
    assert_eq!(printed.len(), current.len(), "{start}: {current:?}");
    for (i, (a, b)) in printed.iter().zip(&current).enumerate() {
        let allowed = if bootstrap.contains(&i) {
            tolerance
        } else {
            EXACT
        };
        assert!(
            (a - b).abs() <= allowed,
            "{start}: the page has {a}, the records give {b} (number {i} of the row). \
             Page: {printed:?}. Records: {current:?}"
        );
    }
}

#[test]
fn published_page_matches_the_records() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("benchmarks/agent-pilot");
    let report = analyze(&root.join("runs.json"), &root.join("mix.json")).unwrap();
    let generated = report.markdown().unwrap();
    let page = fs::read_to_string(root.join("AGGREGATE.md")).unwrap();

    // Cost in dollars of both setups, then the ratio and its bounds.
    assert_row(&page, &generated, "| **Cost** |", 3, &[3, 4], HUNDREDTH);
    let correct = "| Expected correct answers |";
    assert_row(&page, &generated, correct, 3, &[5, 6], TENTH);
    let per_correct = "| **Cost per correct answer** |";
    assert_row(&page, &generated, per_correct, 3, &[3, 4], HUNDREDTH);
    let time = "| Agent time, without building the index |";
    assert_row(&page, &generated, time, 3, &[], EXACT);
    for task in &report.tasks {
        let start = format!("| [`{}`]", task.task);
        assert_row(&page, &generated, &start, 4, &[], EXACT);
    }
    // Ratio and bounds of the cost, then of the cost per correct answer.
    for mix in std::iter::once(&report.mix).chain(&report.subsets) {
        let start = format!("| {} |", mix.label);
        assert_row(&page, &generated, &start, 2, &[1, 2, 4, 5], HUNDREDTH);
    }
    let over_tasks = report.over_tasks.unwrap();
    assert!(
        page.contains(&format!(
            "{:.2} with an interval of\n  {:.2} to {:.2}",
            over_tasks.mean, over_tasks.low, over_tasks.high
        )),
        "the interval over tasks is stale: {over_tasks:?}"
    );
}
