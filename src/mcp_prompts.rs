//! MCP prompts（v1.0.0 P11）——六个内置工作流（对标 abap-adt-mcp 的
//! prompts 形态：`{name, title, description, arguments, render}` 静态模板）。
//!
//! 与上游不同点：文本引用**我们自己的 REST 端点序列**（agent 拿到 prompt
//! 后按步骤调网关），而非上游工具名。挂 `prompts/list` + `prompts/get`
//! 两个 JSON-RPC 方法。

use serde_json::{json, Value};

/// 一个 prompt 定义。
pub struct PromptDef {
    pub name: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    /// (name, description, required)
    pub arguments: &'static [(&'static str, &'static str, bool)],
}

pub(crate) const PROMPTS: &[PromptDef] = &[
    PromptDef {
        name: "create-object",
        title: "Create ABAP object (full lifecycle)",
        description: "Validate → create → write source → activate → unit test → ATC check a new object in the right package/transport.",
        arguments: &[
            ("objectType", "ADT type: prog | class | intf | func | fugr | cds | tabl | stru | msag", true),
            ("name", "Object name (uppercase, /NS/ namespaced ok)", true),
            ("package", "Development package (e.g. $TMP or ZPKG)", true),
            ("purpose", "What the object should do — becomes description + first source sketch", false),
        ],
    },
    PromptDef {
        name: "safe-edit",
        title: "Safe edit of an existing object",
        description: "Read → syntax check → anchored replace → activate → test → diff. Never deletes or releases transports.",
        arguments: &[
            ("object", "Object as type/name (e.g. class/ZCL_ORDER_SERVICE)", true),
            ("change", "What to change, in plain language", true),
        ],
    },
    PromptDef {
        name: "review-transport",
        title: "Review a transport (go/no-go)",
        description: "Diff every object on the transport against its pre-transport version and assess release readiness. Never releases.",
        arguments: &[("transport", "Transport request number (e.g. A4HK900123)", true)],
    },
    PromptDef {
        name: "fix-atc",
        title: "Run ATC and fix findings",
        description: "Run ATC on a target, apply quickfixes where possible, request exemptions for unfixable findings, iterate until priority 1/2 clean.",
        arguments: &[
            ("target", "Object type/name, or package", true),
            ("variant", "ATC check variant (default: system customizing)", false),
        ],
    },
    PromptDef {
        name: "clean-core-check",
        title: "ABAP Cloud readiness check",
        description: "Check objects against SAP's cloudification repository + backend apireleases; report released/deprecated/classic APIs with successors. Changes no code.",
        arguments: &[("target", "Comma-separated names (TABL:MARA) or a source snippet", true)],
    },
    PromptDef {
        name: "debug-dump",
        title: "Root-cause a short dump",
        description: "Find the dump, parse the termination point and stack, read the failing source line, propose a fix at the exact line. Proposes only — no writes.",
        arguments: &[
            ("filter", "Optional filter: user / program / error type / time window", false),
        ],
    },
];

/// prompts/list → prompts 数组（MCP 形状）。
pub(crate) fn prompts_list() -> Value {
    let items: Vec<Value> = PROMPTS
        .iter()
        .map(|p| {
            let args: Vec<Value> = p
                .arguments
                .iter()
                .map(|(n, d, req)| json!({"name": n, "description": d, "required": req}))
                .collect();
            json!({
                "name": p.name,
                "title": p.title,
                "description": p.description,
                "arguments": args,
            })
        })
        .collect();
    json!({ "prompts": items })
}

/// prompts/get {name, arguments} → 渲染后的用户消息。
pub(crate) fn prompts_get(name: &str, args: &Value) -> Result<Value, String> {
    let def = PROMPTS
        .iter()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("Unknown prompt: {name}"))?;
    let get_arg = |key: &str| -> String {
        args.get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let text = match def.name {
        "create-object" => {
            let (t, n, pkg, purpose) = (
                get_arg("objectType"),
                get_arg("name"),
                get_arg("package"),
                get_arg("purpose"),
            );
            format!(
                "Create an ABAP object end to end:\n\
1. GET /api/version — confirm capabilities (adt enabled).\n\
2. POST /api/objects/{objtype}/{name}/meta — confirm the name is free.\n\
3. Pick package {pkg}: resolve its transport via GET /api/cts/requests?status=D (or create one via POST /api/cts/requests).\n\
4. POST /api/objects/{objtype}/{name}/create with description + first source{purpose_clause}; read activated.success — if false, fix problems[] and retry.\n\
5. GET /api/objects/{objtype}/{name}/meta → active must be true.\n\
6. POST /api/tests/aunit (objects: [{{\"type\":\"...\",\"name\":\"...\"}}]) and POST /api/atc/run — fix findings (quickfixes: POST /api/quickfixes/proposals + apply; unfixable: exemption via /api/atc/findings/.../exemption).\n\
Object: {objtype} {name}\nPackage: {pkg}\nPurpose: {purpose}",
                objtype = t,
                name = n,
                pkg = pkg,
                purpose_clause = if purpose.is_empty() { String::new() } else { format!(" (purpose: {purpose})") },
                purpose = purpose,
            )
        }
        "safe-edit" => {
            let (obj, change) = (get_arg("object"), get_arg("change"));
            format!(
                "Edit an existing ABAP object safely:\n\
1. Read current source: GET /api/objects/{obj}/source (or /methods/{{method}} for method-level).\n\
2. Optional: POST /api/objects/{obj}/syntax on the intended new source before writing.\n\
3. Apply the change — anchored replace via PUT /api/objects/{obj}/source (full) or the replace action; method-level via PUT /api/objects/class/.../methods/{{m}}.\n\
4. Read activated.success; fix and retry if false. Verify GET .../meta → active:true.\n\
5. POST /api/tests/aunit on the object; fix regressions.\n\
6. Show what changed: GET /api/objects/{obj}/diff (from previous revision).\n\
Never DELETE the object or release transports in this flow.\n\
Object: {obj}\nChange: {change}",
                obj = obj,
                change = change,
            )
        }
        "review-transport" => {
            let tr = get_arg("transport");
            format!(
                "Review transport {tr} for release readiness:\n\
1. GET /api/cts/requests/{tr} — objects, tasks, status, owner.\n\
2. GET /api/cts/requests/{tr}/diff — unified diff of every diffable object against its pre-transport version (skipped entries carry reasons).\n\
3. For each changed object: read the patch, judge risk (syntax, behavior, cross-system impact). POST /api/tests/aunit on key objects; POST /api/atc/run for findings.\n\
4. Verdict: go / no-go with per-object rationale. NEVER call release — releasing is a human decision.\n\
Transport: {tr}",
                tr = tr,
            )
        }
        "fix-atc" => {
            let (target, variant) = (get_arg("target"), get_arg("variant"));
            let variant_clause = if variant.is_empty() {
                String::new()
            } else {
                format!(" (variant {variant})")
            };
            format!(
                "Run ATC and drive findings to clean:
1. POST /api/atc/run with objects [{target}]{variant_clause} — findings by priority.
2. For each fixable finding: POST /api/quickfixes/proposals (position from the finding) → pick proposal → POST /api/quickfixes/apply (activate:true). Read activated.success.
3. Findings that cannot be fixed (false positives / legacy): GET /api/atc/findings/{{marker}}/exemption → POST .../exemption with approver/reason/justification (leave an audit trail; expiry applies).
4. Re-run ATC; iterate until priority 1 and 2 are clean or exempted.
Target: {target}",
                target = target,
                variant_clause = variant_clause,
            )
        }
        "clean-core-check" => {
            let target = get_arg("target");
            format!(
                "Assess ABAP Cloud readiness (read-only):
1. POST /api/cloud/check with names [{target}] (edition cloud) — released/deprecated/classicAPI/noAPI + successors from SAP's cloudification repository.
2. deprecated items: list successors and propose the migration mapping.
3. api_policy=prohibited outranks everything — flag those first.
4. ATC cloud-variant run (POST /api/atc/run) as the second opinion.
5. Report: per-object status table + migration notes. Changes no code.
Target: {target}",
                target = target,
            )
        }
        "debug-dump" => {
            let filter = get_arg("filter");
            let filter_clause = if filter.is_empty() {
                String::new()
            } else {
                format!(
                    "
Filter: {filter}"
                )
            };
            format!(
                "Root-cause a short dump (read-only analysis):
1. GET /api/dumps/grouped — what keeps failing; pick the group.
2. GET /api/dumps/{{key}}/detail — error type, termination point (include/line/procedure), stack.
3. Read the failing line's source: GET /api/programs/{{program}}/source (around the reported line).
4. Reproduce if useful: POST /api/abap/run with a minimal snippet; watchpoints via a debug session (POST /api/debug/sessions) if step-level insight is needed.
5. Propose the fix at the exact line (anchored replacement text). Do NOT apply without explicit approval.{filter_clause}"
            )
        }
        other => return Err(format!("Unknown prompt: {other}")),
    };
    Ok(json!({
        "description": def.description,
        "messages": [{"role": "user", "content": {"type": "text", "text": text}}],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_six_prompts_with_args() {
        let v = prompts_list();
        let items = v["prompts"].as_array().unwrap();
        assert_eq!(items.len(), 6);
        assert!(items
            .iter()
            .all(|p| p["name"].is_string() && p["arguments"].is_array()));
        let co = items.iter().find(|p| p["name"] == "create-object").unwrap();
        assert!(co["arguments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["name"] == "name"));
    }

    #[test]
    fn get_renders_text_and_rejects_unknown() {
        let v = prompts_get("review-transport", &json!({"transport": "A4HK900123"})).unwrap();
        let text = v["messages"][0]["content"]["text"].as_str().unwrap();
        assert!(text.contains("A4HK900123"));
        assert!(text.contains("/api/cts/requests/A4HK900123/diff"));
        assert!(prompts_get("nope", &json!({})).is_err());
    }

    #[test]
    fn all_six_render_without_panics() {
        for p in PROMPTS {
            let args: Value = p
                .arguments
                .iter()
                .map(|(n, _, _)| (n.to_string(), Value::String("x".into())))
                .collect::<serde_json::Map<String, Value>>()
                .into();
            let v = prompts_get(p.name, &args).unwrap();
            assert!(v["messages"][0]["content"]["text"].as_str().unwrap().len() > 100);
        }
    }
}
