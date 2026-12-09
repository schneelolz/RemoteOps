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
        .any(|character| matches!(character, '\u{2018}'..='\u{201f}' | '\u{2013}'..='\u{2015}'))
    {
        return false;
    }
    let mut quote = None;
    let mut can_start_parameter = true;
    let mut current_parameter: Option<String> = None;
    let mut chars = command.chars().peekable();
    while let Some(character) = chars.next() {
        match quote {
            Some('\'') if character == '\'' => {
                if chars.peek() == Some(&'\'') {
                    let _ = chars.next();
                } else {
                    quote = None;
                    can_start_parameter = true;
                }
            }
            Some('"') if character == '"' => {
                quote = None;
                can_start_parameter = true;
            }
            Some('"') if matches!(character, '$' | '`') => return false,
            Some(_) => {}
            None if matches!(character, '\'' | '"') => {
                if !finish_parameter_token(&mut current_parameter) {
                    return false;
                }
                quote = Some(character);
                can_start_parameter = false;
            }
            None if matches!(
                character,
                '(' | ')' | '{' | '}' | '[' | ']' | '$' | '@' | '='
            ) =>
            {
                return false;
            }
            None if character == ':' => {
                if chars.peek() == Some(&':') {
                    return false;
                }
                if !finish_parameter_token(&mut current_parameter) {
                    return false;
                }
                can_start_parameter = false;
            }
            None if character.is_whitespace() => {
                if !finish_parameter_token(&mut current_parameter) {
                    return false;
                }
                can_start_parameter = true;
            }
            None if character == '-' => {
                if let Some(parameter) = &mut current_parameter {
                    parameter.push(character);
                } else if can_start_parameter {
                    current_parameter = Some(String::from('-'));
                    can_start_parameter = false;
                }
            }
            None => {
                if let Some(parameter) = &mut current_parameter {
                    parameter.push(character);
                }
                can_start_parameter = false;
            }
        }
    }
    if quote.is_some() {
        return false;
    }
    finish_parameter_token(&mut current_parameter)
}

fn finish_parameter_token(current_parameter: &mut Option<String>) -> bool {
    let Some(token) = current_parameter.take() else {
        return true;
    };
    let parameter = token.trim_start_matches('-').to_ascii_lowercase();
    !is_side_effect_common_parameter(&parameter)
}

fn is_side_effect_common_parameter(parameter: &str) -> bool {
    // PowerShell 5.1 中单字母 `-p` 对缺少其他 p* 参数的 cmdlet 可能唯一绑定 `-PipelineVariable`。
    if matches!(parameter, "p" | "ov" | "ev" | "wv" | "iv" | "pv") {
        return true;
    }
    [
        ("outvariable", 4),
        ("errorvariable", 6),
        ("warningvariable", 8),
        ("informationvariable", 12),
        ("pipelinevariable", 2),
    ]
    .into_iter()
    .any(|(full_name, min_prefix_len)| {
        parameter.len() >= min_prefix_len && full_name.starts_with(parameter)
    })
}

#[cfg(test)]
mod tests {
    use super::PowerShellQuery;

    #[test]
    fn rejects_unicode_dashes_and_side_effect_parameter_prefixes() {
        for command in [
            "Get-Process –Name explorer",
            "Get-Process —Name explorer",
            "Get-Process ―Name explorer",
            "Get-Process -ov result",
            "Get-Process -OutVar result",
            "Get-Process -OutV:result",
            "Get-Process -ErrorVar err",
            "Get-Process -WarningVar warn",
            "Get-Process -InformationVar info",
            "Get-Process -PipelineVar pipe",
            "Get-Process -pi pipe",
            "Get-Process -pv pipe",
            "Get-Process -p pipe",
            "Get-Process -p:pipe",
        ] {
            assert!(PowerShellQuery::parse(command).is_none(), "{command}");
        }
        for command in [
            "Get-Process -Name explorer",
            "Get-Process -ErrorAction SilentlyContinue",
            "Get-Process -OutBuffer 10",
            "Get-Service -Name EventLog",
            "Get-ChildItem -Path C:\\Windows",
        ] {
            assert!(PowerShellQuery::parse(command).is_some(), "{command}");
        }
    }

    #[test]
    fn distinguishes_quoted_literals_from_adjacent_side_effect_parameters() {
        for command in [
            "Get-Process \"explorer\"-ov leaked",
            "Get-Date -Format 'yyyy'-OutVariable leaked",
            "Get-Process \"explorer\"-ov:leaked",
            "Get-Process -Name 'a''b'-p leaked",
            "Get-Process -ov\"leaked\"",
        ] {
            assert!(PowerShellQuery::parse(command).is_none(), "{command}");
        }
        for command in [
            "Select-String -Path C:\\app.log -Pattern \"foo -ov bar\"",
            "Select-String -Path C:\\app.log -Pattern 'foo -OutVariable bar'",
            "Select-String -Path C:\\app.log -Pattern \"-p leaked\"",
        ] {
            assert!(PowerShellQuery::parse(command).is_some(), "{command}");
        }
    }
}
