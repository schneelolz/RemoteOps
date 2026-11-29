/// 已解析的一次性 Windows CMD 只读查询。系统工具名只取自固定表。
#[derive(Debug, Eq, PartialEq)]
pub enum CmdQuery<'a> {
    Builtin(&'a str),
    SystemTool {
        executable: &'static str,
        arguments: Vec<&'a str>,
    },
}

impl<'a> CmdQuery<'a> {
    #[must_use]
    pub fn parse(command: &'a str) -> Option<Self> {
        if command.len() > 4096 || command.contains(['\r', '\n']) {
            return None;
        }
        let command = command.trim_matches([' ', '\t']);
        let mut words = command.split_ascii_whitespace();
        let program = words.next()?;
        let arguments: Vec<_> = words.collect();
        if program.eq_ignore_ascii_case("echo")
            && matches!(arguments.as_slice(), [value] if value.eq_ignore_ascii_case("%COMPUTERNAME%"))
        {
            return Some(Self::SystemTool {
                executable: "hostname.exe",
                arguments: vec![],
            });
        }
        if !arguments.iter().all(|word| {
            word.chars()
                .all(|ch| ch.is_alphanumeric() || "._-/:?=*".contains(ch))
        }) {
            return None;
        }
        let name = program
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .unwrap_or(program)
            .to_ascii_lowercase();
        if name == "echo" || name == "ver" {
            return ((name == "echo" || arguments.is_empty())
                && !program.contains('"')
                && command
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || " \t._-/:?=*".contains(ch)))
            .then_some(Self::Builtin(command));
        }
        let executable = match name.as_str() {
            "hostname" if arguments.is_empty() => "hostname.exe",
            "whoami" => "whoami.exe",
            "tasklist" => "tasklist.exe",
            "systeminfo" => "systeminfo.exe",
            "netstat" => "netstat.exe",
            "nslookup" => "nslookup.exe",
            "ping" => "ping.exe",
            "tracert" => "tracert.exe",
            "pathping" => "pathping.exe",
            "arp" | "arp.exe" if arp_query(&arguments) => "arp.exe",
            "ipconfig"
                if arguments.iter().all(|arg| {
                    arg.eq_ignore_ascii_case("/all") || arg.eq_ignore_ascii_case("/displaydns")
                }) =>
            {
                "ipconfig.exe"
            }
            "route"
                if arguments
                    .first()
                    .is_some_and(|arg| arg.eq_ignore_ascii_case("print")) =>
            {
                "route.exe"
            }
            "sc" | "sc.exe"
                if arguments.first().is_some_and(|arg| {
                    [
                        "query",
                        "queryex",
                        "qc",
                        "enumdepend",
                        "getkeyname",
                        "getdisplayname",
                    ]
                    .iter()
                    .any(|verb| arg.eq_ignore_ascii_case(verb))
                }) =>
            {
                "sc.exe"
            }
            "appcmd" | "appcmd.exe" | r"c:\windows\system32\inetsrv\appcmd.exe"
                if appcmd_query(&arguments) =>
            {
                r"inetsrv\appcmd.exe"
            }
            _ => return None,
        };
        Some(Self::SystemTool {
            executable,
            arguments,
        })
    }
}

fn arp_query(arguments: &[&str]) -> bool {
    let mut arguments = arguments.iter().copied().peekable();
    match arguments.next() {
        None => true,
        Some("/?") => arguments.next().is_none(),
        Some("-a" | "-g") => {
            if arguments
                .peek()
                .is_some_and(|address| address.parse::<std::net::Ipv4Addr>().is_ok())
            {
                arguments.next();
            }
            while let Some(option) = arguments.next() {
                match option {
                    "-v" => {}
                    "-N" if arguments
                        .next()
                        .is_some_and(|address| address.parse::<std::net::Ipv4Addr>().is_ok()) => {}
                    _ => return false,
                }
            }
            true
        }
        _ => false,
    }
}

fn appcmd_query(arguments: &[&str]) -> bool {
    let [action, object, rest @ ..] = arguments else {
        return false;
    };
    action.eq_ignore_ascii_case("list")
        && matches!(
            object.to_ascii_lowercase().as_str(),
            "site" | "app" | "apppool" | "vdir" | "config" | "wp" | "request" | "module" | "backup"
        )
        && rest.iter().all(|arg| {
            !arg.starts_with(['/', '-']) || arg.to_ascii_lowercase().starts_with("/text:")
        })
}
