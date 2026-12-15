//! What a Compose file says about where its services listen.
//!
//! Only two facts are read: a service's build context (which repo its code
//! comes from) and its ports. A service that builds from this repo and
//! publishes a port is the producer of that address, from the host's side
//! (`localhost:<published>`) and from the Compose network's side
//! (`<service>:<container port>`). A service built from an image, or one that
//! publishes nothing, is not claimed: a port alone does not say which code
//! listens on it.

use serde_yaml::Value;

use crate::federation::contracts::model::ServiceName;

/// A literal binary or startup dependency declared by a QNX mkifs
/// buildfile. Buildfile variables are deliberately left unresolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QnxBuildfile {
    pub entries: Vec<QnxImageEntry>,
    pub waits: Vec<QnxWaitFor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QnxImageEntry {
    pub target: String,
    pub line: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QnxWaitFor {
    pub path: String,
    pub binary: Option<String>,
    pub line: u32,
}

/// Read the `waitfor` lines of a start-up shell script. The program before one
/// may run in the background, so none is named.
pub fn parse_qnx_start_script(text: &str) -> QnxBuildfile {
    let waits = (1u32..)
        .zip(text.lines())
        .filter_map(|(line, command)| {
            let mut words = command.split_whitespace();
            let path = words
                .next()
                .filter(|word| *word == "waitfor")
                .and(words.next())?;
            Some(QnxWaitFor {
                path: path.to_owned(),
                binary: None,
                line,
            })
        })
        .collect();
    QnxBuildfile {
        entries: Vec::new(),
        waits,
    }
}

/// Read literal image targets and `waitfor` statements from a mkifs
/// buildfile. Variable and search path expansion are intentionally omitted.
pub fn parse_qnx_buildfile(text: &str) -> QnxBuildfile {
    let lines: Vec<_> = text.lines().collect();
    let mut result = QnxBuildfile {
        entries: Vec::new(),
        waits: Vec::new(),
    };
    let mut index = 0;
    while index < lines.len() {
        let line = lines[index].trim();
        let line_number = index as u32 + 1;
        if line.is_empty() || line.starts_with('#') {
            index += 1;
            continue;
        }
        let (attributes, rest) = line
            .strip_prefix('[')
            .and_then(|rest| rest.split_once(']'))
            .map_or(("", line), |(attributes, rest)| (attributes, rest.trim()));
        let inline = rest
            .split_once('=')
            .filter(|(_, value)| value.trim_start().starts_with('{'));
        if let Some((target, first)) = inline {
            let target = target.trim();
            // A script and a boot file (`.bootstrap`) are not programs.
            if attributes != "+script" && !target.is_empty() && !target.starts_with('.') {
                result.entries.push(QnxImageEntry {
                    target: target.to_owned(),
                    line: line_number,
                });
            }
            let mut block = Vec::new();
            let mut depth = 0_i32;
            let mut current = first;
            loop {
                depth += current.matches('{').count() as i32;
                depth -= current.matches('}').count() as i32;
                block.push((index as u32 + 1, current.trim()));
                index += 1;
                if depth <= 0 || index >= lines.len() {
                    break;
                }
                current = lines[index];
            }
            let commands: Vec<_> = block
                .iter()
                .filter_map(|(line, value)| {
                    let value = value.trim();
                    if value == "{" || value == "}" {
                        return None;
                    }
                    let value = value.strip_prefix("{ ").unwrap_or(value);
                    let value = value
                        .strip_suffix(" {")
                        .or_else(|| value.strip_suffix(" }"))
                        .unwrap_or(value)
                        .trim();
                    (!value.is_empty() && !value.starts_with('#'))
                        .then_some((*line, value.to_owned()))
                })
                .collect();
            for (position, (wait_line, command)) in commands.iter().enumerate() {
                let Some(rest) = command.strip_prefix("waitfor") else {
                    continue;
                };
                let path = rest.split_whitespace().next().unwrap_or_default();
                if path.is_empty() {
                    continue;
                }
                let binary = commands[position + 1..]
                    .iter()
                    .find(|(_, next)| !next.starts_with("waitfor"))
                    .and_then(|(_, next)| next.split_whitespace().next())
                    .filter(|token| token.starts_with('/') && !token.starts_with("${"))
                    .map(str::to_owned);
                result.waits.push(QnxWaitFor {
                    path: path.to_owned(),
                    binary,
                    line: *wait_line,
                });
            }
            continue;
        }

        let target = rest
            .split_once('=')
            .map(|(target, _)| target.trim())
            .unwrap_or(rest)
            .split_whitespace()
            .next()
            .unwrap_or_default();
        if !target.is_empty()
            && !target.contains('$')
            && !target.starts_with("waitfor")
            && !target.starts_with("[+")
        {
            result.entries.push(QnxImageEntry {
                target: target.to_owned(),
                line: line_number,
            });
        }
        index += 1;
    }
    result
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposePort {
    /// The host port, when the port is published (`8000:8080`).
    pub host: Option<u16>,
    /// The port the container listens on.
    pub container: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComposeService {
    pub name: String,
    /// The build context as written, relative to the compose file's folder.
    pub build_context: Option<String>,
    pub ports: Vec<ComposePort>,
}

/// Parse the services of one compose file. Unknown keys are ignored.
pub fn parse_compose(text: &str) -> Result<Vec<ComposeService>, String> {
    let doc: Value = serde_yaml::from_str(text).map_err(|e| e.to_string())?;
    let Some(services) = doc.get("services").and_then(Value::as_mapping) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for (name, body) in services {
        let Some(name) = name.as_str() else { continue };
        out.push(ComposeService {
            name: name.to_string(),
            build_context: build_context(body),
            ports: body
                .get("ports")
                .and_then(Value::as_sequence)
                .map(|items| items.iter().filter_map(parse_port).collect())
                .unwrap_or_default(),
        });
    }
    Ok(out)
}

fn build_context(service: &Value) -> Option<String> {
    match service.get("build")? {
        Value::String(s) => Some(s.clone()),
        Value::Mapping(_) => service
            .get("build")
            .and_then(|b| b.get("context"))
            .and_then(Value::as_str)
            .map(str::to_string),
        _ => None,
    }
}

/// A port entry in short or long form. Short: `8000:8080`, `127.0.0.1:8000:8080`,
/// `8080`, with an optional `/tcp` or `/udp`. Long: a mapping with `target` and
/// optional `published`.
fn parse_port(value: &Value) -> Option<ComposePort> {
    match value {
        Value::Number(n) => Some(ComposePort {
            host: None,
            container: n.as_u64()?.try_into().ok()?,
        }),
        Value::String(s) => parse_short(s),
        Value::Mapping(_) => {
            let container = value.get("target")?.as_u64()?.try_into().ok()?;
            let host = value
                .get("published")
                .and_then(|p| p.as_u64().or_else(|| p.as_str()?.parse().ok()))
                .and_then(|p| p.try_into().ok());
            Some(ComposePort { host, container })
        }
        _ => None,
    }
}

fn parse_short(s: &str) -> Option<ComposePort> {
    let s = s.split('/').next()?;
    let parts: Vec<&str> = s.rsplit(':').collect();
    // `container`, `host:container`, or `ip:host:container`. The ip part is
    // never a port, so only the last one or two parts matter.
    let container: u16 = parts.first()?.parse().ok()?;
    let host = parts.get(1).and_then(|p| p.parse().ok());
    Some(ComposePort { host, container })
}

/// `rel` joined to `base` (both repo-relative, `/`-separated), with `.` and
/// `..` resolved. `None` when the result leaves the repo.
pub fn join_repo_relative(base: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = base
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

/// Address claims for the services a repo's compose files produce. `dir` is
/// the compose file's folder relative to the repo root (`""` for the root).
/// Each claim is `(pattern, service)`, with the pattern in `host:port` form.
pub fn producer_claims(
    dir: &str,
    services: &[ComposeService],
    owner: &ServiceName,
) -> Vec<(String, ServiceName)> {
    let mut out = Vec::new();
    for svc in services {
        let Some(context) = svc.build_context.as_deref() else {
            continue;
        };
        // A build that leaves the repo is another repo's code; not claimed here.
        if join_repo_relative(dir, context).is_none() {
            continue;
        }
        if svc.ports.is_empty() {
            continue;
        }
        for port in &svc.ports {
            out.push((format!("{}:{}", svc.name, port.container), owner.clone()));
            if let Some(host) = port.host {
                out.push((format!("localhost:{host}"), owner.clone()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qnx_buildfile_reads_literal_entries_and_waitfor_commands() {
        let parsed = parse_qnx_buildfile(
            "[type=link] /bin/devc-sensor = ${QNX_TARGET}/bin/devc-sensor\nhelper-binary\n[+script] startup = {\n waitfor /dev/sensor 10\n /bin/consumer\n}\n${QNX_TARGET}/bin/ignored\n",
        );
        assert_eq!(parsed.entries.len(), 2);
        assert_eq!(parsed.entries[0].target, "/bin/devc-sensor");
        assert_eq!(parsed.entries[1].target, "helper-binary");
        assert_eq!(parsed.waits.len(), 1);
        assert_eq!(parsed.waits[0].path, "/dev/sensor");
        assert_eq!(parsed.waits[0].binary.as_deref(), Some("/bin/consumer"));
    }

    #[test]
    fn qnx_buildfile_leaves_unresolved_waitfor_binary_absent() {
        let parsed = parse_qnx_buildfile("[+script] startup = {\n waitfor ${DEVICE_PATH}\n}\n");
        assert_eq!(parsed.waits.len(), 1);
        assert_eq!(parsed.waits[0].path, "${DEVICE_PATH}");
        assert_eq!(parsed.waits[0].binary, None);
    }

    #[test]
    fn qnx_buildfile_reads_an_inline_file_as_one_entry() {
        let parsed = parse_qnx_buildfile(
            "[virtual=x86_64,multiboot] .bootstrap = {\n startup-x86 -v\n}\n[perms=0555] check.sh = {\necho \"=== a\"\nwaitfor /dev/sensor\nif true; then { brake-client; } fi\n}\nnotes = { one line }\n[type=link] ls=toybox\nbrake-client\n",
        );
        let targets: Vec<_> = parsed
            .entries
            .iter()
            .map(|e| (e.target.as_str(), e.line))
            .collect();
        assert_eq!(
            targets,
            [
                ("check.sh", 4),
                ("notes", 9),
                ("ls", 10),
                ("brake-client", 11)
            ]
        );
        assert_eq!(parsed.waits.len(), 1);
        assert_eq!(
            (parsed.waits[0].path.as_str(), parsed.waits[0].line),
            ("/dev/sensor", 6)
        );
    }

    fn owner() -> ServiceName {
        ServiceName("storefront-svc".into())
    }

    #[test]
    fn short_port_forms_are_read() {
        assert_eq!(
            parse_short("8000:8080"),
            Some(ComposePort {
                host: Some(8000),
                container: 8080
            })
        );
        assert_eq!(
            parse_short("127.0.0.1:8000:8080/tcp"),
            Some(ComposePort {
                host: Some(8000),
                container: 8080
            })
        );
        assert_eq!(
            parse_short("8080"),
            Some(ComposePort {
                host: None,
                container: 8080
            })
        );
    }

    #[test]
    fn long_and_numeric_port_forms_are_read() {
        let doc = "services:\n  a:\n    ports:\n      - target: 3000\n        published: 3001\n      - 80\n";
        let svcs = parse_compose(doc).unwrap();
        assert_eq!(
            svcs[0].ports,
            vec![
                ComposePort {
                    host: Some(3001),
                    container: 3000
                },
                ComposePort {
                    host: None,
                    container: 80
                },
            ]
        );
    }

    #[test]
    fn build_context_is_read_in_string_and_mapping_form() {
        let doc = "services:\n  a:\n    build: .\n  b:\n    build:\n      context: ..\n      dockerfile: x\n  c:\n    image: nginx\n";
        let svcs = parse_compose(doc).unwrap();
        assert_eq!(svcs[0].build_context.as_deref(), Some("."));
        assert_eq!(svcs[1].build_context.as_deref(), Some(".."));
        assert_eq!(svcs[2].build_context, None);
    }

    #[test]
    fn contexts_resolve_inside_the_repo_and_escapes_are_rejected() {
        assert_eq!(
            join_repo_relative(".devcontainer", ".."),
            Some(String::new())
        );
        assert_eq!(join_repo_relative("", "./app"), Some("app".into()));
        assert_eq!(join_repo_relative("", "../other"), None);
    }

    #[test]
    fn a_built_published_service_claims_both_its_addresses() {
        let svcs = parse_compose(
            "services:\n  storefront:\n    build: .\n    ports:\n      - 3000:3000\n",
        )
        .unwrap();
        let claims = producer_claims("", &svcs, &owner());
        assert!(claims.contains(&("storefront:3000".into(), owner())));
        assert!(claims.contains(&("localhost:3000".into(), owner())));
    }

    #[test]
    fn an_image_service_and_an_unpublished_service_are_not_claimed() {
        let svcs = parse_compose(
            "services:\n  dashboard:\n    image: x/dashboard\n    ports:\n      - 9000:80\n  saleor:\n    build: ..\n    command: sleep infinity\n",
        )
        .unwrap();
        assert!(producer_claims(".devcontainer", &svcs, &owner()).is_empty());
    }

    #[test]
    fn a_build_from_another_repo_is_not_claimed() {
        let svcs = parse_compose("services:\n  x:\n    build: ../other\n    ports:\n      - 1:2\n")
            .unwrap();
        assert!(producer_claims("", &svcs, &owner()).is_empty());
    }
}
