use std::collections::HashSet;
use std::mem;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::{info, warn};

use super::catalogue::{self, COLUMNS, Fnv};
use super::llm::{self, Llm, Task};
use crate::covers::{self, Face};
use crate::jellyfin::Refusal;
use crate::job::Context;
use crate::model::{CollectionId, ItemId, LibraryItem};
use crate::report::{Change, Report, describe};
use crate::seasons::Season;

pub(crate) const STATE_FILE: &str = "curator/shelves.json";
const OVERVIEW_CHARS: usize = 120;
const NAME_CHARS: usize = 40;
const NAME_LIMIT: usize = 60;
const BLURB_CHARS: usize = 140;
const BLURB_LIMIT: usize = 200;
const HISTORY: usize = 16;
const WEEK_SECS: i64 = 7 * 24 * 3600;
const FOLDER_UNSAFE: [char; 9] = ['"', '<', '>', '|', ':', '*', '?', '\\', '/'];

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct State {
    pub(crate) current: Vec<Shelf>,
    pub(crate) incoming: Vec<Shelf>,
    pub(crate) retired: Vec<Shelf>,
    pub(crate) history: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Shelf {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) titles: Option<Vec<ItemId>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    pub(crate) id: CollectionId,
    pub(crate) name: String,
    pub(crate) created_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) blurb: Option<String>,
}

#[derive(Debug)]
pub(super) struct Rules<'a> {
    pub count: usize,
    pub min: usize,
    pub max: usize,
    pub prefix: &'a str,
    pub avoid: &'a HashSet<String>,
    pub taken: &'a HashSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Proposal {
    pub name: String,
    pub blurb: Option<String>,
    pub titles: Vec<usize>,
}

pub(super) async fn run(ctx: &Context) -> anyhow::Result<Report> {
    let config = &ctx.config().curator;
    let mut llm = Llm::new(ctx)?;
    let mut report = ctx.report();
    let mut state: State = ctx.state().load(STATE_FILE)?;
    let leftovers = mem::take(&mut state.incoming);
    state.retired.extend(leftovers);
    let Some(items) = catalogue::scan(ctx).await? else {
        return Ok(report);
    };
    if items.len() < config.shelf_min_titles {
        info!(
            titles = items.len(),
            "the library is too small for a shelf; nothing to do"
        );
        return Ok(report);
    }
    let seed = ctx.now().timestamp().as_second().div_euclid(WEEK_SECS);
    let sample = sample(&items, config.shelf_catalogue_limit, seed);

    let taken: HashSet<String> = ctx
        .jellyfin()
        .collections()
        .await?
        .iter()
        .map(|collection| fold(&collection.name))
        .collect();
    let mut avoid: Vec<&str> = state.history.iter().map(String::as_str).collect();
    avoid.extend(
        ctx.config()
            .seasons
            .season
            .iter()
            .map(|season| season.name.as_str()),
    );
    let avoid_set: HashSet<String> = avoid.iter().map(|name| fold(name)).collect();
    let seasons = &ctx.config().seasons;
    let today = ctx.now().date();
    let on_screen: Vec<&Season> = seasons
        .season
        .iter()
        .filter(|season| seasons.enabled && season.is_active(today))
        .collect();
    let rules = Rules {
        count: config.shelf_count,
        min: config.shelf_min_titles,
        max: config.shelf_max_titles,
        prefix: &config.shelf_prefix,
        avoid: &avoid_set,
        taken: &taken,
    };
    let lines: Vec<String> = sample
        .iter()
        .map(|item| catalogue::line(item, OVERVIEW_CHARS))
        .collect();
    let task = Task {
        name: "shelves",
        system: system_prompt(&rules, config.shelf_language.trim(), &avoid, &on_screen),
        user: format!(
            "Catalogue ({COLUMNS}):\n{}",
            catalogue::numbered(lines.iter().map(String::as_str))
        ),
        schema: schema(),
    };
    let answer = llm
        .ask(&task, |value| read_answer(value, sample.len(), &rules))
        .await;
    llm.log_totals(ctx.job());
    let proposals = match answer {
        Ok(proposals) => proposals,
        Err(error) => {
            report.error(format_args!(
                "no new shelves, the current ones stay: {error}"
            ));
            return Ok(report);
        }
    };
    if ctx.cancelled() {
        return Ok(report);
    }

    let mut created = Vec::new();
    for proposal in proposals {
        if ctx.cancelled() {
            break;
        }
        let name = format!("{}{}", config.shelf_prefix, proposal.name)
            .trim()
            .to_owned();
        let members: Vec<ItemId> = proposal.titles.iter().map(|&at| sample[at].id).collect();
        match ctx.jellyfin().create_collection(&name, &members).await {
            Ok(id) => {
                let change =
                    Change::new("create", &name).detail(format!("{} titles", members.len()));
                report.change(if id.is_placeholder() {
                    change
                } else {
                    change.item(id.item_id())
                });
                let shelf = Shelf {
                    id,
                    name,
                    created_at: Timestamp::now(),
                    blurb: proposal.blurb,
                    titles: Some(members),
                    model: Some(llm.model().to_owned()),
                };
                report.history.shelves.push(super::history::ShelfEvent {
                    retired: false,
                    shelf: shelf.clone(),
                });
                if !ctx.dry_run() {
                    state.incoming.push(shelf);
                    ctx.state().save(STATE_FILE, &state)?;
                }
                created.push(proposal.name);
            }
            Err(error) if matches!(error.refusal(), Some(Refusal::NameTaken { .. })) => {
                report.error(format_args!("skipped the shelf \"{name}\": {error}"));
            }
            Err(error) => {
                report.error(format_args!(
                    "cannot create the shelf \"{name}\": {}",
                    describe(&error)
                ));
            }
        }
    }
    if created.is_empty() {
        warn!("no new shelf was created; the current shelves stay");
        return Ok(report);
    }
    for shelf in &state.incoming {
        let face = Face {
            id: shelf.id,
            name: &shelf.name,
            text: Some(shelf.blurb.as_deref().unwrap_or_default()),
        };
        covers::dress_new(ctx, &face, &mut report).await;
    }

    let mut standing = if ctx.dry_run() {
        state.current.clone()
    } else {
        mem::take(&mut state.current)
    };
    standing.sort_by_key(|shelf| shelf.created_at);
    let retire = retire_count(standing.len(), created.len(), config.shelf_count);
    let stale: Vec<Shelf> = standing.drain(..retire).collect();
    let previous = if ctx.dry_run() {
        stale
            .into_iter()
            .chain(state.retired.iter().cloned())
            .collect()
    } else {
        standing.append(&mut state.incoming);
        state.current = standing;
        state.retired.extend(stale);
        for name in created {
            state.history.retain(|old| !old.eq_ignore_ascii_case(&name));
            state.history.push(name);
        }
        let excess = state.history.len().saturating_sub(HISTORY);
        state.history.drain(..excess);
        ctx.state().save(STATE_FILE, &state)?;
        mem::take(&mut state.retired)
    };
    let mut kept = Vec::new();
    for shelf in previous {
        if ctx.cancelled() {
            kept.push(shelf);
            continue;
        }
        match ctx.jellyfin().delete_collection(shelf.id).await {
            Ok(()) => {
                report.change(Change::new("delete", &shelf.name));
                report.history.shelves.push(super::history::ShelfEvent {
                    retired: true,
                    shelf,
                });
            }
            Err(error) if error.refusal().is_some() => report.error(format_args!(
                "cannot delete the old shelf \"{}\", delete it by hand: {error}",
                shelf.name
            )),
            Err(error) => {
                report.error(format_args!(
                    "cannot delete the old shelf \"{}\" yet: {}",
                    shelf.name,
                    describe(&error)
                ));
                kept.push(shelf);
            }
        }
    }
    if !ctx.dry_run() {
        state.retired = kept;
        ctx.state().save(STATE_FILE, &state)?;
    }
    Ok(report)
}

pub(super) fn retire_count(standing: usize, created: usize, count: usize) -> usize {
    standing.min(created.max((standing + created).saturating_sub(count)))
}

fn sample(items: &[LibraryItem], limit: usize, seed: i64) -> Vec<&LibraryItem> {
    if items.len() <= limit {
        return items.iter().collect();
    }
    let salt = Fnv::new().bytes(&seed.to_le_bytes());
    let mut keyed: Vec<(u64, usize)> = items
        .iter()
        .enumerate()
        .map(|(at, item)| (salt.text(&item.id.to_string()).finish(), at))
        .collect();
    keyed.sort_unstable();
    let mut chosen: Vec<usize> = keyed[..limit].iter().map(|&(_, at)| at).collect();
    chosen.sort_unstable();
    chosen.into_iter().map(|at| &items[at]).collect()
}

fn system_prompt(rules: &Rules, language: &str, avoid: &[&str], on_screen: &[&Season]) -> String {
    let mut text = format!(
        "You are the editor of a streaming service's home screen. From the catalogue, build {count} themed shelves, \
the rows a streaming service shows such as \"Rainy Day Mysteries\" or \"Feel-Good Family Nights\".
Rules:
- Give each shelf a short, catchy name in {language} of at most {NAME_CHARS} characters, without any of these characters: \" < > | : * ? \\ /
- Give each shelf a blurb: one sentence in {language} of at most {BLURB_CHARS} characters that tells a viewer what the shelf offers.
- Put between {min} and {max} titles from the catalogue on each shelf, chosen because they truly share its theme.
- Make the shelves differ from each other: mix moods, settings, eras, subjects and styles rather than plain genres.
- Refer to titles only by their index.
",
        count = rules.count,
        min = rules.min,
        max = rules.max,
    );
    if !avoid.is_empty() {
        let names: Vec<String> = avoid
            .iter()
            .map(|name| format!("\"{}\"", catalogue::clean(name)))
            .collect();
        text.push_str(&format!(
            "- Do not use these names or close variants: {}.\n",
            names.join(", ")
        ));
    }
    if !on_screen.is_empty() {
        let rows: Vec<String> = on_screen
            .iter()
            .map(|season| {
                let name = catalogue::clean(&season.name);
                match season.hint.as_deref().map(catalogue::clean) {
                    Some(hint) if !hint.is_empty() => format!("\"{name}\" ({hint})"),
                    _ => format!("\"{name}\""),
                }
            })
            .collect();
        text.push_str(&format!(
            "- These seasonal rows are already on the home screen: {}. Do not build a shelf around the same theme as one of them, \
and do not fill a shelf mostly with titles that belong on one of them; a single such title on a shelf with a different theme is fine.\n",
            rows.join("; ")
        ));
    }
    text.push_str(
        "Reply with a single JSON object and nothing else, in this shape:\n\
{\"shelves\":[{\"name\":\"<shelf name>\",\"blurb\":\"<one sentence>\",\"titles\":[<index>,<index>]}]}",
    );
    text
}

fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "shelves": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "blurb": { "type": "string" },
                        "titles": { "type": "array", "items": { "type": "integer" } },
                    },
                    "required": ["name", "blurb", "titles"],
                    "additionalProperties": false,
                },
            },
        },
        "required": ["shelves"],
        "additionalProperties": false,
    })
}

pub(super) fn read_answer(
    value: &Value,
    size: usize,
    rules: &Rules,
) -> Result<Vec<Proposal>, String> {
    let entries =
        llm::entries(value, "shelves").ok_or("expected a JSON object with a `shelves` array")?;
    let mut problems = Vec::new();
    let mut names = HashSet::new();
    let mut shelves = Vec::new();
    for entry in entries {
        if shelves.len() == rules.count {
            break;
        }
        let Some(name) = entry
            .get("name")
            .and_then(Value::as_str)
            .map(clean_name)
            .filter(|name| !name.is_empty())
        else {
            problems.push("a shelf has no name".to_owned());
            continue;
        };
        let lower = fold(&name);
        let full = fold(&format!("{}{name}", rules.prefix));
        if rules.avoid.contains(&lower) || rules.taken.contains(&full) || names.contains(&lower) {
            problems.push(format!("the name \"{name}\" is already in use"));
            continue;
        }
        let mut seen = HashSet::new();
        let titles: Vec<usize> = entry
            .get("titles")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(llm::index)
            .filter_map(|index| index.checked_sub(1))
            .filter(|&at| at < size && seen.insert(at))
            .take(rules.max)
            .collect();
        if titles.len() < rules.min {
            problems.push(format!(
                "\"{name}\" has {} valid title indexes, it needs at least {}",
                titles.len(),
                rules.min
            ));
            continue;
        }
        names.insert(lower);
        let blurb = entry
            .get("blurb")
            .and_then(Value::as_str)
            .map(clean_blurb)
            .filter(|blurb| !blurb.is_empty());
        shelves.push(Proposal {
            name,
            blurb,
            titles,
        });
    }
    if shelves.is_empty() {
        return Err(if problems.is_empty() {
            "the answer contains no shelves".into()
        } else {
            problems.join("; ")
        });
    }
    if !problems.is_empty() {
        warn!(problems = %problems.join("; "), "dropped some proposed shelves");
    }
    Ok(shelves)
}

fn fold(name: &str) -> String {
    words(name).join(" ").to_lowercase()
}

fn words(text: &str) -> Vec<&str> {
    text.split(|c: char| c.is_whitespace() || c.is_control() || FOLDER_UNSAFE.contains(&c))
        .filter(|word| !word.is_empty())
        .collect()
}

pub(super) fn clean_name(raw: &str) -> String {
    let name = words(raw).join(" ");
    let name = name
        .trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | '*' | '“' | '”' | '‘' | '’' | '«' | '»'
            ) || c.is_whitespace()
        })
        .to_owned();
    if name.chars().count() <= NAME_LIMIT {
        return name;
    }
    let cut: String = name.chars().take(NAME_LIMIT).collect();
    match cut.rfind(' ') {
        Some(space) => cut[..space].trim_end().to_owned(),
        None => cut,
    }
}

fn clean_blurb(raw: &str) -> String {
    let blurb = raw
        .split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let blurb = blurb.trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”'));
    if blurb.chars().count() <= BLURB_LIMIT {
        return blurb.to_owned();
    }
    let cut: String = blurb.chars().take(BLURB_LIMIT).collect();
    match cut.rfind(' ') {
        Some(space) => format!("{}…", cut[..space].trim_end()),
        None => cut,
    }
}
