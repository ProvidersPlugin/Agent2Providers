//! 服务声明清单由云端动态给出，与官方客户端一致：先按 OfficeAce 业务类型查询，
//! 取不到带声明的清单再回退为不带业务类型；清单为空表示云端没有需要签署的声明，按空清单下单。
//! 只签署用户在界面确认时看到过的声明（路径与版本逐条一致）；界面没有展示过的不代签。

use super::{client, control::Context, credentials::Credentials, errors, util};
use agent2api_wasm_sdk::{json, Error, Result, Value};

const QUERY: &str = "/v1/agreement?biz_type=OfficeAce";
const FALLBACK: &str = "/v1/agreement";
const SITE: &str = "https://www.huaweicloud.com";
/// 官方客户端固定展示在声明清单最前面的隐私政策：只用于展示，云端清单里没有就不代签。
const PRIVACY: &str = "sa_prp";
/// 云端暂时取不到清单或清单为空时展示的两份声明；旧版界面也写死了这两条。
const BASELINE: [(&str, &str); 2] = [
    ("/declaration/officeace.html", "果办服务声明"),
    ("/declaration/agentarts.html", "AgentArts 服务声明"),
];
/// 官方客户端内置的声明标题，云端没有给出 statement_title 时沿用。
const TITLES: [(&str, &str); 5] = [
    ("sa_prp", "隐私政策声明"),
    ("fsa_test", "华为云公测试用服务协议"),
    ("agentarts", "AgentArts 服务声明"),
    ("tsa-codearts-doer", "CodeArts 代码智能体服务声明"),
    ("officeace", "果办服务声明"),
];

#[derive(Clone)]
pub struct Statement {
    /// 云端的 privacy_statement 原值，签署时原样带回。
    pub statement: String,
    pub version: String,
    pub title: String,
    /// 声明文件名去掉扩展名后的标识，例如 sa_prp。
    key: String,
    /// 可供用户阅读的完整地址；拼不出可信链接时为空，这种声明不展示也不代签。
    url: Option<String>,
    pub accepted: bool,
}

/// 用户在界面确认时看到过的声明：路径与版本都一致才视为同一条。
#[derive(Clone, PartialEq)]
pub struct Consent {
    pub statement: String,
    pub version: String,
}

/// 界面确认开通时回传的声明清单；形状不对的条目直接丢弃。
pub fn consented(payload: &Value) -> Vec<Consent> {
    payload["agreements"]
        .as_array()
        .into_iter()
        .flatten()
        .take(32)
        .filter_map(|row| {
            let consent = Consent {
                statement: util::text(row, &["statement"]),
                version: util::text(row, &["version"]),
            };
            (clean(&consent.statement, 2048) && clean(&consent.version, 128))
                .then_some(consent)
        })
        .collect()
}

fn clean(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && !text.chars().any(|ch| ch.is_control() || ch.is_whitespace())
}

/// 下单前把声明处理到“全部已同意”：返回可直接带进下单请求的清单，云端没有声明时为空数组。
pub fn settle(context: &mut Context, consented: &[Consent]) -> Result<Vec<Value>> {
    let rows = latest(|path| context.cloud("GET", path, None))?;
    let pending: Vec<&Statement> = rows.iter().filter(|row| !row.accepted).collect();
    if pending.is_empty() {
        return Ok(submit_list(&rows));
    }
    let unseen: Vec<&str> = pending
        .iter()
        .filter(|row| !consented.iter().any(|seen| same(seen, row)))
        // 旧版界面和手机端不回传清单：只放行它们一直展示的那两份声明。
        .filter(|row| !(consented.is_empty() && baseline(row)))
        .map(|row| row.title.as_str())
        .collect();
    if !unseen.is_empty() {
        return Err(Error::http(
            409,
            format!(
                "官方返回了这里尚未展示的服务声明（{}），为避免代替你同意未阅读的条款，未签署；请重新查询套餐后再开通，或先在官方客户端确认",
                unseen.join("、")
            ),
        ));
    }
    let list: Vec<Value> = pending
        .iter()
        .map(|row| {
            json!({ "privacy_statement": row.statement, "version": row.version, "agree_declaration": 1 })
        })
        .collect();
    // 提交结果不明时不能当作失败重来，下面一律回读；其它明确拒绝原样返回。
    if let Err(error) = context.cloud("POST", FALLBACK, Some(&json!({ "agreement_list": list })))
    {
        if error.code.as_deref() != Some(errors::UNCERTAIN) {
            return Err(error);
        }
    }
    let rows = latest(|path| context.cloud("GET", path, None))?;
    if rows.iter().any(|row| !row.accepted) {
        return Err(Error::http(
            409,
            "服务声明尚未确认生效，未提交套餐订单；请稍后查询或在官方客户端确认",
        ));
    }
    Ok(submit_list(&rows))
}

/// 给界面展示的清单：列出云端返回的全部声明，其中没有隐私政策时排在最前面（与官方弹窗一致）。
pub fn preview(credential: &Credentials) -> Vec<Value> {
    match latest(|path| client::cloud(credential, "GET", path, None, false)) {
        Ok(rows) if !rows.is_empty() => {
            let shown = display(&rows);
            if shown.is_empty() { fallback() } else { shown }
        }
        // 取不到清单或云端没有声明时先展示这两份；开通时仍以云端最新清单为准。
        _ => fallback(),
    }
}

fn fallback() -> Vec<Value> {
    BASELINE
        .iter()
        .map(|(path, title)| json!({ "title": title, "url": format!("{SITE}{path}") }))
        .collect()
}

fn display(rows: &[Statement]) -> Vec<Value> {
    let has_privacy = rows.iter().any(|row| row.key == PRIVACY);
    let mut shown: Vec<Value> = rows
        .iter()
        .filter(|row| row.url.is_some())
        .map(|row| {
            json!({ "title": row.title, "url": row.url, "statement": row.statement, "version": row.version })
        })
        .collect();
    if !shown.is_empty() && !has_privacy {
        shown.insert(
            0,
            json!({ "title": "隐私政策声明", "url": format!("{SITE}/declaration/{PRIVACY}.html") }),
        );
    }
    shown
}

/// 与官方客户端一致：OfficeAce 业务类型返回成功且带声明时直接使用，否则回退为不带业务类型再查一次。
fn latest<F>(mut request: F) -> Result<Vec<Statement>>
where
    F: FnMut(&str) -> Result<Value>,
{
    let value = match request(QUERY) {
        Ok(value) => {
            let rows = statements(&value)?;
            if !rows.is_empty() {
                return Ok(rows);
            }
            request(FALLBACK)?
        }
        Err(_) => request(FALLBACK)?,
    };
    statements(&value)
}

fn statements(value: &Value) -> Result<Vec<Statement>> {
    let rows = records(value);
    let list: Vec<Statement> = rows.iter().filter_map(|row| statement(row)).collect();
    // 云端有条目却解析不出可签署的声明，说明清单格式变了，不能当成“无需签署”。
    if !rows.is_empty() && list.is_empty() {
        return Err(Error::http(
            503,
            "暂时无法核实服务声明签署状态，请稍后重试",
        ));
    }
    Ok(list)
}

/// 与官方客户端的取值顺序一致：直接是数组、agreement_list、data / result / payload，或单条声明。
fn records(value: &Value) -> Vec<&Value> {
    const KEYS: [&str; 3] = ["data", "result", "payload"];
    fn objects(rows: &[Value]) -> Vec<&Value> {
        rows.iter().filter(|row| row.is_object()).collect()
    }
    match value {
        Value::Array(rows) => objects(rows),
        Value::Object(_) => {
            if let Some(rows) = value["agreement_list"].as_array() {
                let rows = objects(rows);
                if !rows.is_empty() {
                    return rows;
                }
            }
            for key in KEYS {
                match &value[key] {
                    Value::Array(rows) => {
                        let rows = objects(rows);
                        if !rows.is_empty() {
                            return rows;
                        }
                    }
                    nested if nested.is_object() => {
                        let rows = records(nested);
                        if !rows.is_empty() {
                            return rows;
                        }
                    }
                    _ => {}
                }
            }
            if util::text(value, &["privacy_statement"]).is_empty() {
                Vec::new()
            } else {
                vec![value]
            }
        }
        _ => Vec::new(),
    }
}

fn statement(row: &Value) -> Option<Statement> {
    let statement = util::text(row, &["privacy_statement"]);
    let version = util::text(row, &["version"]);
    if !clean(&statement, 2048) || !clean(&version, 128) {
        return None;
    }
    let name = statement
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or("")
        .to_ascii_lowercase();
    let key = [".html", ".htm"]
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))
        .unwrap_or(&name)
        .to_string();
    let explicit = util::text(row, &["statement_title"]);
    let known = TITLES.iter().find(|(name, _)| *name == key);
    Some(Statement {
        title: if clean(&explicit, 200) {
            explicit
        } else {
            known
                .map(|(_, title)| (*title).to_string())
                .unwrap_or_else(|| statement.clone())
        },
        url: if statement.starts_with("https://") {
            Some(statement.clone())
        } else if statement.starts_with('/') {
            Some(format!("{SITE}{statement}"))
        } else {
            known.map(|(name, _)| format!("{SITE}/declaration/{name}.html"))
        },
        key,
        accepted: accepted(row),
        statement,
        version,
    })
}

fn accepted(row: &Value) -> bool {
    const FIELDS: [&str; 11] = [
        "agree_declaration",
        "agree_flag",
        "agree_status",
        "accepted",
        "isAccepted",
        "agreementSigned",
        "signed",
        "is_signed",
        "isSigned",
        "agreement_status",
        "agree_flag",
    ];
    FIELDS.iter().find_map(|field| flag(&row[*field])) == Some(true)
}

/// 官方同时接受数字、布尔和多种字符串写法；读不出明确取值时不算已同意。
fn flag(value: &Value) -> Option<bool> {
    match value {
        Value::Number(number) => match number.as_f64() {
            Some(1.0) => Some(true),
            Some(0.0) => Some(false),
            _ => None,
        },
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "enabled" | "agree" => Some(true),
            "0" | "false" | "off" | "disabled" | "disagree" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn submit_list(rows: &[Statement]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            json!({ "agree_declaration": 1, "version": row.version, "privacy_statement": row.statement })
        })
        .collect()
}

fn same(seen: &Consent, row: &Statement) -> bool {
    seen.statement == row.statement && seen.version == row.version
}

fn baseline(row: &Statement) -> bool {
    BASELINE.iter().any(|(path, _)| *path == row.statement)
}
