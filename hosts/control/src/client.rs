//! 本地入口的操作：预检、启动、热切换、线路检查、规则和登录。

use crate::{
    adapter::{Context, Request},
    preflight::{Identity, preflight},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use wataru_base::{Abort, Fault, Result};
use wataru_config::Plan;
use wataru_fetch::Https;
use wataru_policy::{Policy, PolicyProfile, Request as Target, database};
use wataru_routing::{Purpose, preview};
use wataru_supervisor::{Command, Role, Setup, Work, command};
use wataru_transports::{cloudflare, uu};

impl Context {
    pub async fn client(&self, request: &Request, signal: &Abort) -> Result<Value> {
        match request.action.as_str() {
            "identity" => {
                request.read::<Identity>("identity")?.check()?;
                Ok(json!({}))
            }
            "preflight" => {
                self.verify_kernel(signal).await?;
                let setup = request.read("config")?;
                let plan = signal.attempt(Box::pin(preflight(&setup, &self.rules_file()))).await?;
                Ok(summary(&plan))
            }
            "start" => {
                self.verify_kernel(signal).await?;
                let setup: Setup = request.read("config")?;
                signal.attempt(Box::pin(preflight(&setup, &self.rules_file()))).await?;
                self.launch(request, Work::Client(Box::new(setup)), signal).await
            }
            "apply" => self.apply(request, signal).await,
            "checkRoute" => {
                let setup: Setup = request.read("config")?;
                let route_id = request.text("routeID");
                // 只核对这一条线路。它不必属于正在使用的配置。
                let focused = Setup { configuration: setup.configuration.focused(route_id), ..setup };
                signal.attempt(Box::pin(preflight(&focused, &self.rules_file()))).await?;
                let check = json!({
                    "routeID": route_id, "configuration": focused.configuration, "components": focused.components,
                    "limitMs": request.value("limitMs"),
                });
                self.command(request, details("check", check), signal).await
            }
            "disconnect" => self.command(request, details("tunnelID", request.text("tunnelID").into()), signal).await,
            "probe" => {
                self.command(request, details("probe", request.value("probe").unwrap_or_default()), signal).await
            }
            "networkChanged" => {
                let network = request.value("networkID").map(|id| details("networkID", id));
                self.command(request, network.unwrap_or_default(), signal).await
            }
            "clearLearning" => self.command(request, Map::new(), signal).await,
            "uu" => self.uu(request, signal).await,
            "cloudflareLogin" => {
                cloudflare::login(&self.guard, &request.read("cloudflare")?, signal).await?;
                Ok(json!({}))
            }
            "policyPreview" => self.preview(request),
            "updateRules" => self.update_rules(signal).await,
            _ => Err(Fault::plain("未知控制操作")),
        }
    }

    fn rules_file(&self) -> PathBuf {
        self.state_dir.join("rules.json")
    }

    /// 让运行中的实例改用另一份配置，不重启入口。`compare` 只判断代价。
    async fn apply(&self, request: &Request, signal: &Abort) -> Result<Value> {
        let setup: Setup = request.read("config")?;
        let compare = request.is_on("compare");
        if !compare {
            signal.attempt(Box::pin(preflight(&setup, &self.rules_file()))).await?;
        }
        let mut apply = json!({
            "compare": compare, "requestID": request.id, "routeID": request.text("routeID"),
            "configRevision": request.text("configRevision"), "configuration": setup.configuration,
            "components": setup.components, "reload": request.is_on("reload"), "limitMs": request.value("limitMs"),
        });
        apply.as_object_mut().expect("字面量是对象").retain(|_, value| !value.is_null());
        self.command(request, details("apply", apply), signal).await
    }

    async fn uu(&self, request: &Request, signal: &Abort) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Operation {
            command: String,
            #[serde(default)]
            helper: String,
            #[serde(default)]
            state_dir: String,
        }
        let Operation { command, helper, state_dir } = request.read("uu")?;
        let command = match command.as_str() {
            "login" => uu::Command::Login,
            "devices" => uu::Command::Devices,
            "logout" => uu::Command::Logout,
            "status" => uu::Command::Status,
            _ => return Err(Fault::plain("未知 UU 操作")),
        };
        uu::run(&helper, &state_dir, command, signal, |data| self.progress(request, data)).await
    }

    /// 编译规则并预览一个目标。给出 `config` 时与实际运行使用同一份计划，结论包含去向和可用的线路；只给出
    /// `policy` 时只检查规则本身。
    fn preview(&self, request: &Request) -> Result<Value> {
        let database = database::read_database(Some(&self.rules_file()))?;
        let plan = match request.value("config") {
            Some(_) => {
                let setup: Setup = request.read("config")?;
                let network = setup.network_id.unwrap_or_default();
                Some((Plan::new(setup.configuration)?, network))
            }
            None => None,
        };
        let policy = match &plan {
            Some((plan, _)) => plan.compile(&database)?,
            None => {
                let profile = request.body.get("policy").cloned().map(PolicyProfile::from).unwrap_or_default();
                Policy::new(&profile, &database)?
            }
        };
        let mut answer = Map::from_iter([
            ("version".to_owned(), policy.version().into()),
            ("conflicts".to_owned(), policy.conflicts().into()),
        ]);
        let (host, app) = (request.text("host"), request.body["app"].as_str());
        if !host.is_empty() {
            let target = Target { host: Some(host), app, ..Target::default() };
            let decision = match &plan {
                Some((plan, network)) => json!(preview(plan, &policy, Purpose::Business, &target, network)?),
                None => json!(policy.decide(&target)?),
            };
            answer.insert("decision".to_owned(), decision);
        }
        Ok(answer.into())
    }

    async fn update_rules(&self, signal: &Abort) -> Result<Value> {
        let updated = database::update_database(&self.rules_file(), &Https::default(), signal).await?;
        let run = |action: &str, expected: Option<Value>| {
            let request = Command { expected, ..Command::new(Role::Client, self.state_dir.clone(), action) };
            command(&self.kernel, request, signal, |_| {})
        };
        let current = run("snapshot", None).await?;
        if current["state"] == "listening" {
            run("reloadRules", Some(current)).await?;
        }
        Ok(json!({"version": updated.version()}))
    }
}

fn details(name: &str, value: Value) -> Map<String, Value> {
    Map::from_iter([(name.to_owned(), value)])
}

/// 内核实际会用到的内容。控制台据此显示和核对，不自行推断。
fn summary(plan: &Plan) -> Value {
    let routes: Vec<_> = plan.routes().iter().map(|route| &route.id).collect();
    let endpoints: Vec<_> = plan.endpoints().map(|endpoint| &endpoint.id).collect();
    json!({
        "routeID": plan.route_id(), "direct": plan.is_direct(), "routes": routes, "endpoints": endpoints,
        "needsRoutes": plan.needs_routes(), "fixedTarget": plan.configuration().inbound.fixed_target,
    })
}
