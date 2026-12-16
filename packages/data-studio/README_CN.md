# Data Studio — ZCode 插件

**让 AI 编码助手用自然语言安全地访问你的所有数据库。**

本插件打包了 [Data Studio MCP server](https://www.npmjs.com/package/@geek-fun/data-studio-mcp)(117 个 `data_studio__*` 工具)与 agent 使用指引。

- **SQL**(经 [SqlKit](https://github.com/geek-fun/sqlkit)):68 种连接配置(PostgreSQL、MySQL、SQL Server、Oracle、SQLite、DuckDB、ClickHouse、Snowflake、BigQuery 等)。
- **NoSQL**(经 [DocKit](https://github.com/geek-fun/dockit)):Elasticsearch、OpenSearch、MongoDB、DynamoDB。

English documentation in [README.md](README.md)。

## 前置条件

MCP 包开源。在 SqlKit 或 DocKit 中启用本地桥接需要登录具有 [GEEKFUN Data Studio 旗舰版或 7 天试用权限](https://www.geekfun.club/zh/pricing)的账号。首次使用建议只授权一个只读开发连接。

1. 安装并启动 [DocKit](https://github.com/geek-fun/dockit) 和/或 [SqlKit](https://github.com/geek-fun/sqlkit),并添加数据库连接。
2. 保持桌面应用 **Settings → MCP Bridge → Auto-start** 开启(默认开启)。
3. PATH 中需有 Node.js ≥ 18(MCP server 通过 `npx -y @geek-fun/data-studio-mcp@0.1.12` 启动)。

## 披露信息

| 项目 | 说明 |
|---|---|
| MCP server | 一个 stdio server:`npx -y @geek-fun/data-studio-mcp@0.1.12`(npm 包 `@geek-fun/data-studio-mcp`) |
| 网络访问 | 仅 `127.0.0.1`,与 dockit/sqlkit 本地 bridge 通信(端口 9120/9121);首次 `npx` 下载会访问 npm registry;无其他端点,无遥测 |
| 凭据 | 不收集、不存储、不传输;LLM 只能看到不透明的 `connection_id`,真实凭据在桌面应用内部解析 |
| 命令执行 | 仅启动 MCP server 进程(Node.js);无 shell 脚本,无 hooks |
| 文件写入 | 插件本身不写入任何文件 |
| 外部服务 | 无 |

## 安全模型

- 凭据永不离开桌面应用:工具只接受 `connection_id`。
- 三级权限,在 dockit/sqlkit 中配置:Read Only / Data Read-Write / Full Access。
- 破坏性操作(DELETE、DROP、TRUNCATE)始终在客户端弹出显式确认。

## 许可证

Apache 2.0,见仓库根目录 [LICENSE](../../LICENSE)。
