/// 已核对的系统模块、命令名和原始参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerShellQuery<'a> {
    pub module: &'static str,
    pub name: &'a str,
    pub arguments: &'a str,
}

impl<'a> PowerShellQuery<'a> {
    #[must_use]
    pub fn parse(command: &'a str) -> Option<Self> {
        let command = command.trim();
        if command.len() > 4096
            || command.contains(['\r', '\n', ';', '|', '&', '>', '<', '`'])
            || command.contains("$(")
            || command.contains("@(")
        {
            return None;
        }
        let name = command.split_whitespace().next()?;
        let module = match name.to_ascii_lowercase().as_str() {
            "get-process" | "get-service" | "get-computerinfo" | "get-wmiobject"
            | "get-childitem" | "get-item" | "get-content" | "get-location" | "test-path" => {
                "Microsoft.PowerShell.Management"
            }
            "get-nettcpconnection"
            | "get-netudpendpoint"
            | "get-netipaddress"
            | "get-netipconfiguration"
            | "get-netroute"
            | "test-netconnection" => "NetTCPIP",
            "get-ciminstance" => "CimCmdlets",
            "get-acl" => "Microsoft.PowerShell.Security",
            "get-command" => "Microsoft.PowerShell.Core",
            "resolve-dnsname" => "DnsClient",
            "get-filehash" | "get-date" | "get-host" | "get-variable" | "select-string"
            | "write-output" => "Microsoft.PowerShell.Utility",
            _ => return None,
        };
        if !is_simple_powershell_invocation(command) {
            return None;
        }
        Some(Self {
            module,
            name,
            arguments: command[name.len()..].trim_start(),
        })
    }
}

fn is_simple_powershell_invocation(command: &str) -> bool {
    if command
        .chars()
        .any(|character| matches!(character, '\u{2018}'..='\u{201f}'))
    {
        return false;
    }
    let mut quote = None;
    let mut chars = command.chars().peekable();
    while let Some(character) = chars.next() {
        match quote {
            Some('\'') if character == '\'' => {
                if chars.peek() == Some(&'\'') {
                    let _ = chars.next();
                } else {
                    quote = None;
                }
            }
            Some('"') if character == '"' => quote = None,
            Some('"') if matches!(character, '$' | '`') => return false,
            None if matches!(character, '\'' | '"') => quote = Some(character),
            None if matches!(
                character,
                '(' | ')' | '{' | '}' | '[' | ']' | '$' | '@' | '='
            ) =>
            {
                return false;
            }
            None if character == ':' && chars.peek() == Some(&':') => return false,
            Some(_) | None => {}
        }
    }
    if quote.is_some() {
        return false;
    }

    !command.split_whitespace().any(|argument| {
        let parameter = argument
            .split_once(':')
            .map_or(argument, |(name, _)| name)
            .to_ascii_lowercase();
        matches!(
            parameter.as_str(),
            "-outvariable"
                | "-ov"
                | "-errorvariable"
                | "-ev"
                | "-warningvariable"
                | "-wv"
                | "-informationvariable"
                | "-iv"
                | "-pipelinevariable"
                | "-pv"
        )
    })
}
