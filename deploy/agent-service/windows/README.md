# RemoteOps Agent Windows Service

这是被控端的可选后台宿主，不改变 `remoteops-agent` 核心运行逻辑和权限模型。

## 安装

先准备不含真实 Token、密码或私钥的 Agent 配置文件，然后使用管理员 PowerShell：

```powershell
.\Install-RemoteOpsAgentService.ps1 `
  -ConfigPath .\agent-config.json `
  -StartService
```

首次登记不需要入网码或部署级 Agent 注册 Token。服务只需读取包含 Relay 地址和 TLS 信任配置的 `agent-config.json`；首次登记成功并生成 `agent-state.json` 后，后续重连使用恢复令牌。Service 没有证书确认界面，公网 CA 可直接使用系统可信根，自签名或私有 CA 必须由管理员在配置中预置 `ca_cert` 或已核对的 `tls_fingerprint`。

上段为通用 `AutoPerBoot` 产品流程。定制受管产品使用公共宿主并显式选择 `.managed()`，需要独立资产登记证明，上线默认无码；接口和凭据部署规则见[定制服务接入](../../../docs/integrations/custom-service-agent.md)。

三个脚本均接受 `-ServiceName`，安装器还接受 `-DisplayName`，默认值保留原通用服务。定制服务名必须与产品 `ServiceOptions::new` 一致，同时传入独立 `-InstallRoot`、`-DataRoot` 和定制 `-ServiceExecutable`。安装器复用自动启动和 SCM 故障恢复设置，不需要复制脚本；状态查询同时指定准确 `-StatusFile`。安装器不会自动分发登记证明，安装前将文件安全部署到配置引用的绝对路径并设置服务账号读取 ACL。

默认使用 `NT AUTHORITY\LocalService`，配置、身份状态、传输目录和短期状态位于 `C:\ProgramData\RemoteOps\Agent`。**强烈建议保持默认的 `LocalService` 低权限运行，并优先通过下文按需最小授权脚本精准开放目标服务或业务目录权限**，不要直接改用 `-AllowLocalSystem`（只有明确的实验环境才应使用 `-AllowLocalSystem`）。

## 按需最小授权（`Grant-RemoteOpsServiceScope.ps1`）

当默认低权限 `NT AUTHORITY\LocalService`（SID `S-1-5-19` / SDDL `LS`）需要启停特定业务 Windows 服务，或读取/写入指定业务目录时，使用管理员 PowerShell 运行同目录下的 `Grant-RemoteOpsServiceScope.ps1`：

```powershell
# 先用 -WhatIf 预览变更，不实际修改权限
.\Grant-RemoteOpsServiceScope.ps1 `
  -ServiceNames MyAppWorker,MyAppApi `
  -ReadPaths 'D:\Apps\MyApp\config' `
  -WritePaths 'D:\Apps\MyApp\logs' `
  -WhatIf

# 确认无误后执行精准授权
.\Grant-RemoteOpsServiceScope.ps1 `
  -ServiceNames MyAppWorker,MyAppApi `
  -ReadPaths 'D:\Apps\MyApp\config' `
  -WritePaths 'D:\Apps\MyApp\logs'

# 不再需要时按相同范围精准撤销
.\Grant-RemoteOpsServiceScope.ps1 `
  -ServiceNames MyAppWorker,MyAppApi `
  -ReadPaths 'D:\Apps\MyApp\config' `
  -WritePaths 'D:\Apps\MyApp\logs' `
  -Revoke
```

安全边界说明：

- `-ServiceNames`：校验服务名格式（`^[A-Za-z0-9_.-]{1,128}$`），读取当前服务 SDDL 后幂等追加（或 `-Revoke` 精准移除）仅针对 `LS` 的 `(A;;LCRPWP;;;LS)`（仅含查询状态 `LC`、启动 `RP`、停止 `WP`，不授予删除、修改配置或更改权限）。
- `-ReadPaths`：校验路径存在、不含符号链接/重解析点、拒绝盘符根目录、`%SystemRoot%` 根、`%SystemRoot%\System32\config`、`%SystemRoot%\ServiceProfiles`、`%SystemRoot%\NTDS`、`%ProgramData%\RemoteOps`、`%ProgramData%\Microsoft` 与 `Users` 目录，通过 .NET `Get-Acl` / `Set-Acl` 授予 `S-1-5-19` `ReadAndExecute`（目录带 `ContainerInherit, ObjectInherit`）；`-Revoke` 使用 `RemoveAccessRuleSpecific` 仅精准撤回本脚本授予的 ACE，绝不误删路径原有系统 `LocalService` 权限。
- `-WritePaths`：除要求存在目录且不含符号链接/重解析点外，硬拒绝系统盘/盘符根目录、`%SystemRoot%` 及其子目录、`%ProgramData%\RemoteOps`、`%ProgramData%\Microsoft`、`Users` 目录以及 `%ProgramFiles%`、`%ProgramFiles(x86)%`、`%ProgramData%` 根本身，仅允许明确的业务子目录授予 `S-1-5-19` `Modify`（`-Revoke` 同样通过 `RemoveAccessRuleSpecific` 精准撤回）。

服务运行在 Session 0，不能操作用户桌面、映射盘或仅安装在某个用户目录中的工具。需要交互式现场协助时，使用 `remoteops-agent-gui.exe`；需要开机后台运行时，使用本服务。

## 状态和卸载

```powershell
.\Get-RemoteOpsAgentStatus.ps1
.\Uninstall-RemoteOpsAgentService.ps1
```

卸载默认保留配置、Agent 身份状态和传输目录；只有明确指定 `-PurgeData` 才清理数据。

