use std::collections::{BTreeMap, HashSet};

use anyhow::anyhow;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use super::catalogue::{self, COLUMNS, Fnv};
use super::llm::{self, Llm, LlmError, Task};
use crate::job::Context;
use crate::model::{ItemId, SeasonKey};
use crate::report::{Change, Report};
use crate::seasons::Season;
use crate::verdicts::{VERDICTS_FILE, Verdict, Verdicts};

const STATE_FILE: &str = "curator/classify.json";
const OVERVIEW_CHARS: usize = 300;

const SYSTEM: &str = "\
You sort the titles of a home media library into seasonal collections.
For each title and each season, judge how well the title fits the season and give a confidence from 0 to 1: \
1 when the story is about the season or set during it, 0.7 when it is strongly associated with it and widely watched then, \
0.4 when it only shares the mood, 0 when it has nothing to do with it.
Use what you know about the title as well as the overview; original titles may be in any language.
Reply with a single JSON object and nothing else, in this shape:
{\"titles\":[{\"index\":<title index>,\"seasons\":[{\"key\":\"<season key>\",\"confidence\":<0 to 1>}]}]}
Include every title index exactly once. List only seasons with a confidence of at least 0.2 and give an empty seasons list when none fits. Use only the season keys given.";

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Cache {
    titles: BTreeMap<ItemId, Cached>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Cached {
    fingerprint: String,
    #[serde(default)]
    seasons: BTreeMap<SeasonKey, f32>,
}

#[derive(Debug, Default, PartialEq)]
pub(super) struct Answers {
    pub titles: Vec<(usize, BTreeMap<SeasonKey, f32>)>,
    pub dropped: usize,
}

pub(super) async fn run(ctx: &Context) -> anyhow::Result<Report> {
    let mut llm = Llm::new(ctx)?;
    let mut report = ctx.report();
    let seasons = &ctx.config().seasons.season;
    if seasons.is_empty() {
        info!("no seasons are configured; nothing to classify");
        return Ok(report);
    }
    let mut cache: Cache = ctx
        .state()
        .load_opt(STATE_FILE)
        .map_err(|error| anyhow!("{error}; delete it to start the classification over"))?
        .unwrap_or_default();
    let previous = Verdicts::load(ctx.state()).map_err(|error| {
        anyhow!("{error}; delete it and the next run rebuilds it from the classification cache")
    })?;
    let Some(items) = catalogue::scan(ctx).await? else {
        return Ok(report);
    };
    let base = fingerprint_base(llm.model(), seasons);
    let lines: Vec<String> = items
        .iter()
        .map(|item| catalogue::line(item, OVERVIEW_CHARS))
        .collect();
    let fingerprints: Vec<String> = lines
        .iter()
        .map(|line| format!("{:016x}", base.text(line).finish()))
        .collect();
    let pending: Vec<usize> = (0..items.len())
        .filter(|&at| {
            cache
                .titles
                .get(&items[at].id)
                .is_none_or(|cached| cached.fingerprint != fingerprints[at])
        })
        .collect();
    report.skip_many((items.len() - pending.len()) as u64);

    let keys: Vec<SeasonKey> = seasons.iter().map(|season| season.key.clone()).collect();
    let schema = schema(&keys);
    let preamble = season_list(seasons);
    let batch_size = ctx.config().curator.classify_batch_size;
    let mut reviewed = HashSet::new();
    for batch in pending.chunks(batch_size) {
        if ctx.cancelled() || llm.exhausted() {
            break;
        }
        let task = Task {
            name: "season_classification",
            system: SYSTEM.into(),
            user: format!(
                "{preamble}\nTitles ({COLUMNS}):\n{}",
                catalogue::numbered(batch.iter().map(|&at| lines[at].as_str()))
            ),
            schema: schema.clone(),
        };
        let answers = match llm
            .ask(&task, |value| read_answer(value, batch.len(), &keys))
            .await
        {
            Ok(answers) => answers,
            Err(LlmError::Budget(_)) => break,
            Err(error) => {
                report.error(format_args!("a batch of {} titles: {error}", batch.len()));
                if error.ends_run() {
                    break;
                }
                continue;
            }
        };
        if answers.dropped > 0 {
            warn!(
                dropped = answers.dropped,
                "ignored parts of the model answer that name no listed title, season or valid confidence"
            );
        }
        for (position, verdicts) in answers.titles {
            let at = batch[position];
            if !verdicts.is_empty() {
                report.change(
                    Change::new("classify", items[at].label())
                        .item(items[at].id)
                        .detail(describe(&verdicts)),
                );
            }
            cache.titles.insert(
                items[at].id,
                Cached {
                    fingerprint: fingerprints[at].clone(),
                    seasons: verdicts,
                },
            );
            reviewed.insert(items[at].id);
        }
        ctx.state().save(STATE_FILE, &cache)?;
    }
    llm.log_totals(ctx.job());

    let present: HashSet<ItemId> = items.iter().map(|item| item.id).collect();
    let before = cache.titles.len();
    cache.titles.retain(|id, _| present.contains(id));
    if cache.titles.len() != before {
        ctx.state().save(STATE_FILE, &cache)?;
    }
    let remaining = pending.len() - reviewed.len();
    if remaining > 0 {
        info!(
            remaining,
            requests = llm.sent(),
            "titles still wait for a classification; later runs continue"
        );
    }

    let mut verdicts = Verdicts::new(llm.model(), ctx.now().timestamp());
    for key in &keys {
        verdicts.seasons.insert(key.clone(), Vec::new());
    }
    for (id, cached) in &cache.titles {
        for (key, confidence) in &cached.seasons {
            if let Some(list) = verdicts.seasons.get_mut(key)
                && *confidence > 0.0
            {
                list.push(Verdict {
                    item: *id,
                    confidence: *confidence,
                });
            }
        }
    }
    for (key, list) in previous.iter().flat_map(|previous| &previous.seasons) {
        if let Some(target) = verdicts.seasons.get_mut(key) {
            target.extend(list.iter().copied().filter(|verdict| {
                present.contains(&verdict.item) && !cache.titles.contains_key(&verdict.item)
            }));
        }
    }
    for list in verdicts.seasons.values_mut() {
        list.sort_by(|a, b| {
            b.confidence
                .total_cmp(&a.confidence)
                .then(a.item.cmp(&b.item))
        });
    }
    verdicts
        .meta
        .insert("titles".into(), items.len().to_string());
    verdicts
        .meta
        .insert("pending".into(), remaining.to_string());
    // Diff published scores, including answers cached by earlier previews.
    let mut scores = Vec::new();
    let names: BTreeMap<_, _> = items.iter().map(|item| (item.id, item)).collect();
    for (key, values) in &verdicts.seasons {
        let mut pairs = BTreeMap::new();
        for old in previous.iter().flat_map(|v| v.season(key)) {
            pairs.insert(old.item, (Some(old.confidence), None));
        }
        for new in values {
            pairs.entry(new.item).or_default().1 = Some(new.confidence);
        }
        for (item, (before, after)) in pairs {
            if (before != after || reviewed.contains(&item))
                && let Some(title) = names.get(&item)
            {
                scores.push(super::history::Score {
                    item,
                    name: title.label(),
                    key: key.clone(),
                    before,
                    after,
                });
            }
        }
    }
    // When the journal cap applies, preserve changes that cross the cutoff first.
    let qualifies =
        |score: Option<f32>| score.is_some_and(|s| s >= ctx.config().seasons.min_confidence);
    scores.sort_by_key(|s| {
        (
            qualifies(s.before) == qualifies(s.after),
            s.before == s.after,
        )
    });
    report.history.review = Some(super::history::Review {
        revision: verdicts.generated_at,
        model: verdicts.model.clone(),
        evaluated: reviewed.len(),
        pending: remaining,
        scores,
    });
    let summary = verdicts
        .seasons
        .iter()
        .map(|(key, list)| format!("{key} {}", list.len()))
        .collect::<Vec<_>>()
        .join(", ");
    report.change(Change::new("write", VERDICTS_FILE).detail(summary));
    if ctx.dry_run() {
        info!(dry_run = true, "would write {VERDICTS_FILE}");
    } else {
        verdicts.save(ctx.state())?;
    }
    Ok(report)
}

fn fingerprint_base(model: &str, seasons: &[Season]) -> Fnv {
    let mut sorted: Vec<&Season> = seasons.iter().collect();
    sorted.sort_by(|a, b| a.key.cmp(&b.key));
    let mut hash = Fnv::new().text(SYSTEM).text(model);
    for season in sorted {
        hash = hash
            .text(season.key.as_str())
            .text(&season.name)
            .text(season.hint.as_deref().unwrap_or_default());
    }
    hash
}

fn season_list(seasons: &[Season]) -> String {
    let mut text = String::from("Seasons (key: name. description):\n");
    for season in seasons {
        text.push_str(&format!(
            "- {}: {}.",
            season.key,
            catalogue::clean(&season.name)
        ));
        if let Some(hint) = season.hint.as_deref().map(catalogue::clean)
            && !hint.is_empty()
        {
            text.push(' ');
            text.push_str(&hint);
        }
        text.push('\n');
    }
    text
}

fn schema(keys: &[SeasonKey]) -> Value {
    json!({
        "type": "object",
        "properties": {
            "titles": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "index": { "type": "integer" },
                        "seasons": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "key": { "type": "string", "enum": keys },
                                    "confidence": { "type": "number" },
                                },
                                "required": ["key", "confidence"],
                                "additionalProperties": false,
                            },
                        },
                    },
                    "required": ["index", "seasons"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["titles"],
        "additionalProperties": false,
    })
}

pub(super) fn read_answer(
    value: &Value,
    count: usize,
    keys: &[SeasonKey],
) -> Result<Answers, String> {
    let entries =
        llm::entries(value, "titles").ok_or("expected a JSON object with a `titles` array")?;
    let mut answers = Answers::default();
    let mut seen = vec![false; count];
    for entry in entries {
        let position = entry
            .get("index")
            .and_then(llm::index)
            .and_then(|index| index.checked_sub(1))
            .filter(|&position| position < count);
        let verdicts = entry.get("seasons").and_then(Value::as_array);
        let (Some(position), Some(verdicts)) = (position, verdicts) else {
            answers.dropped += 1;
            continue;
        };
        if std::mem::replace(&mut seen[position], true) {
            answers.dropped += 1;
            continue;
        }
        let mut seasons = BTreeMap::new();
        for verdict in verdicts {
            let key = verdict
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .and_then(|name| {
                    keys.iter()
                        .find(|key| key.as_str().eq_ignore_ascii_case(name))
                });
            let confidence = verdict
                .get("confidence")
                .and_then(llm::number)
                .filter(|confidence| (0.0..=1.0).contains(confidence));
            match (key, confidence) {
                (Some(key), Some(confidence)) => {
                    if confidence > 0.0 {
                        seasons.entry(key.clone()).or_insert(confidence as f32);
                    }
                }
                _ => answers.dropped += 1,
            }
        }
        answers.titles.push((position, seasons));
    }
    if answers.titles.is_empty() && count > 0 {
        return Err(format!(
            "no entry has an `index` from 1 to {count} with a `seasons` list"
        ));
    }
    Ok(answers)
}

fn describe(verdicts: &BTreeMap<SeasonKey, f32>) -> String {
    verdicts
        .iter()
        .map(|(key, confidence)| format!("{key} {confidence:.2}"))
        .collect::<Vec<_>>()
        .join(", ")
}
