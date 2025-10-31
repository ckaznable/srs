use std::{collections::BTreeMap, path::PathBuf, sync::LazyLock};

use anyhow::Result;
use chrono::{DateTime, Local};
use directories::ProjectDirs;
use rig::{
    client::CompletionClient,
    completion::Prompt,
    providers::gemini::{self, completion::gemini_api_types::AdditionalParameters},
};
use rss::Channel;
use tokio::{io::AsyncReadExt, task::JoinSet};

mod tui;

pub struct ItemInMap {
    date: String,
    link: String,
}

#[derive(Debug)]
pub struct DataRow {
    id: String,
    link: String,
    date: String,
    title: String,
    desc: String,
}

#[derive(Default)]
pub struct DataRowBuf {
    id: Option<String>,
    link: Option<String>,
    date: Option<String>,
    title: Option<String>,
    desc: Option<String>,
}

impl DataRowBuf {
    pub fn pop(&mut self) -> DataRow {
        DataRow {
            id: self.id.take().unwrap_or_default(),
            link: self.link.take().unwrap_or_default(),
            date: self.date.take().unwrap_or_default(),
            title: self.title.take().unwrap_or_default(),
            desc: self.desc.take().unwrap_or_default(),
        }
    }
}

const TARGET_LANG: &str = "zh-TW";
const PROMPT: &str = const_format::formatcp!(
        r#"
Rules:
1. Output only the translated text.
2. Do not include the original text.
3. Do not include any explanations, quotation marks, or introductory phrases like "Here is the translation:".
4. Do not translate any lines that start with "id:". These lines must be output exactly as they appear in the original text.
Translate the following text into {}.
"#,
        TARGET_LANG);

pub static PROJ_DIRS: LazyLock<ProjectDirs> =
    LazyLock::new(|| ProjectDirs::from("", "", "srs").unwrap());

#[tokio::main]
async fn main() -> Result<()> {
    let mut src_buf = String::new();
    let mut user_source = PROJ_DIRS.config_dir().join(".src");

    if cfg!(debug_assertions) {
        let test_src = PathBuf::from("./.src");
        if test_src.exists() {
            user_source = test_src;
        }
    }

    if user_source.exists() {
        let mut f = tokio::fs::File::open(user_source).await?;
        f.read_to_string(&mut src_buf).await?;
    }

    let sources: Vec<&str> = src_buf.split('\n').collect();
    let client = reqwest::Client::new();
    let mut set = JoinSet::new();
    for url in sources {
        let client = client.clone();
        let url = url.to_owned();

        set.spawn(async move {
            let Ok(res) = client.get(url).send().await else {
                return None;
            };

            let content = res.bytes().await.ok()?;
            let channel = Channel::read_from(&content[..]).ok()?;
            Some(channel)
        });
    }

    let mut buf = String::new();
    let mut items_map = BTreeMap::new();
    while let Some(Ok(res)) = set.join_next().await {
        let Some(channel) = res else {
            continue;
        };

        let items = channel.items;
        for item in items.iter() {
            match item {
                rss::Item {
                    title: Some(title),
                    description: Some(description),
                    guid: Some(guid),
                    link: Some(link),
                    pub_date: Some(date),
                    ..
                } => {
                    let id = guid.value.clone();
                    buf.push_str(&format!("id:{}\n{}\n{}\n\n", &id, title, description));

                    let date = date.to_owned();
                    let date = match DateTime::parse_from_rfc2822(&date) {
                        Ok(d) => d.with_timezone(&Local).to_rfc3339(),
                        _ => date,
                    };

                    items_map.insert(
                        id,
                        ItemInMap {
                            date,
                            link: link.to_owned(),
                        },
                    );
                }
                _ => continue,
            }
        }
    }

    let llm = gemini::Client::new(&std::env::var("SRS_GEMINI_API_KEY").unwrap_or_default());
    let llm = llm
        .agent("gemini-2.5-flash")
        .additional_params(serde_json::to_value(AdditionalParameters::default())?)
        .build();

    let response = llm.prompt(format!("{}\n{}", PROMPT, buf)).await?;
    let data = parse_llm_response_to_data_row(response, items_map);

    println!("{:?}", data);

    Ok(())
}

fn parse_llm_response_to_data_row(res: String, map: BTreeMap<String, ItemInMap>) -> Vec<DataRow> {
    let mut rows = vec![];
    let mut buf = DataRowBuf::default();
    for line in res.lines() {
        match line {
            "" => {
                if buf.id.is_none() {
                    continue;
                }

                let Some(item) = map.get(buf.id.as_ref().unwrap()) else {
                    continue;
                };

                buf.date = Some(item.date.to_owned());
                buf.link = Some(item.link.to_owned());

                rows.push(buf.pop());
            }
            l if l.starts_with("id:") => {
                buf.id = Some(l[3..].to_owned());
            }
            l => {
                if buf.title.is_none() {
                    buf.title = Some(l.to_owned());
                    continue;
                }

                if buf.desc.is_none() {
                    buf.desc = Some(l.to_owned());
                    continue;
                }
            }
        }
    }

    rows
}
