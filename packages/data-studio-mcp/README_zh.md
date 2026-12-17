<div align="center">

<img src="https://raw.githubusercontent.com/geek-fun/data-studio-agent/master/docs/images/data-studio-agent.svg" width="96" height="96" alt="Data Studio Agent logo" />

# @geek-fun/data-studio-mcp

**让你的 AI 编程智能体（Claude Code、Cursor、Windsurf、OpenCode、Codex）安全访问所有数据库，一切用自然语言。**

**本地优先。企业级安全。开源开放。**

[![npm version](https://img.shields.io/npm/v/@geek-fun/data-studio-mcp?color=orange&logo=npm)](https://www.npmjs.com/package/@geek-fun/data-studio-mcp)
[![Downloads](https://img.shields.io/npm/dt/@geek-fun/data-studio-mcp?color=orange&logo=npm)](https://www.npmjs.com/package/@geek-fun/data-studio-mcp)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg&logo=apache)](https://github.com/geek-fun/data-studio-agent/blob/master/LICENSE)

<p>
  <img src="https://img.shields.io/badge/SQL-68%20connection%20profiles%20via%20SqlKit-336791"/>
  <img src="https://img.shields.io/badge/NoSQL-Elasticsearch%20%7C%20OpenSearch%20%7C%20MongoDB%20%7C%20DynamoDB-47A248"/>
  <img src="https://img.shields.io/badge/MCP-000000&logo=modelcontextprotocol&logoColor=white"/>
  <img src="https://img.shields.io/badge/TypeScript-3178C6?logo=typescript&logoColor=white"/>
</p>

[📖 产品页](https://www.geekfun.club/zh/products/data-studio-agent/) · [npm](https://www.npmjs.com/package/@geek-fun/data-studio-mcp) · [DocKit](https://github.com/geek-fun/dockit) · [SqlKit](https://github.com/geek-fun/sqlkit) · [Releases](https://github.com/geek-fun/data-studio-agent/releases)

[English](README.md) · 简体中文

</div>

---

让你的 AI 编程助手（Claude Code、Cursor、Windsurf、OpenCode、Codex）安全访问所有数据库。直接用自然语言提问，让它查询数据、查看表结构、编写 SQL 或 NoSQL 查询。支持：

- **SQL 数据库**（通过 [SqlKit](https://github.com/geek-fun/sqlkit)）：**68 种连接配置**（PostgreSQL、MySQL、SQL Server、Oracle、SQLite、DuckDB、ClickHouse、Snowflake、BigQuery 等）
- **NoSQL 数据库**（通过 [DocKit](https://github.com/geek-fun/dockit)）：Elasticsearch、OpenSearch、MongoDB、DynamoDB

如果已经装了桌面应用，只需两步：安装本包，然后把它加到你的 AI 工具里。无需部署服务器、无需管理 API Key。一切都在你本机运行。

## 环境要求

MCP 包开源。在 SqlKit 或 DocKit 中启用本地桥接需要登录具有 [GEEKFUN Data Studio 旗舰版或 7 天试用权限](https://www.geekfun.club/zh/pricing)的账号。首次使用建议只授权一个只读开发连接。

1. 安装 [DocKit](https://github.com/geek-fun/dockit) 和/或 [SqlKit](https://github.com/geek-fun/sqlkit)（免费、开源）
2. 启动应用并添加至少一个数据库连接
3. 确认 **设置 → MCP Bridge → 自动启动** 已开启（默认开启）

两个应用都装可获得完整工具集，SQL 和 NoSQL。装一个即可开始使用。

## 安装

**全局安装（推荐）：**

```bash
npm install -g @geek-fun/data-studio-mcp
```

**或不安装直接运行**（每次执行）：

```bash
npx -y @geek-fun/data-studio-mcp
```

包只需下载一次，之后在本地运行。你的数据永远不会离开你的电脑。

## 添加到你的 AI 工具

### Claude Code

在 MCP 配置中添加：

```json
{
  "mcpServers": {
    "data-studio": {
      "command": "npx",
      "args": ["-y", "@geek-fun/data-studio-mcp"]
    }
  }
}
```

### Cursor / Windsurf / OpenCode / 其他 MCP 客户端

添加一个新的 MCP 服务器：

| 设置 | 值 |
|---|---|
| 类型 (Type) | stdio |
| 命令 (Command) | `npx` |
| 参数 (Args) | `-y @geek-fun/data-studio-mcp` |

### DeepSeek Harness

将以下 overlay 保存为 `data-studio.cordis.yml`，启动时执行 `dsh web --patch "$PWD/data-studio.cordis.yml"`：

```yaml
- insert:
    - id: data-studio-mcp
      name: '@deepseek-ai/dsh-mcp-client'
      config:
        serverName: data-studio
        transport: stdio
        command: npx
        args: ['-y', '@geek-fun/data-studio-mcp']
```

要跨会话保留，将 `insert` 补丁合并进 `$DSH_HOME/cordis.patch.yml`。工具名为 `mcp__data-studio__*`。

### WorkBuddy / CodeBuddy CLI

```bash
codebuddy mcp add --scope user data-studio -- npx -y @geek-fun/data-studio-mcp
```

或将上方 Cursor/Windsurf 的 `mcpServers` 条目加入项目级 `.mcp.json`（用户级为 `~/.codebuddy/.mcp.json`）。

## 使用方法

连接成功后，直接用自然语言提问即可。AI 助手会为你调用数据库工具：

- "列出我 PostgreSQL 数据库中的所有表"
- "从 Elasticsearch 的 `orders*` 索引中找出最近 10 条订单"
- "在 MongoDB 中查找所有年龄大于 30 的用户"
- "执行这条查询并解释结果"

AI 助手可以查看表结构、运行查询、探索你的数据，然后展示它执行的每一条查询。

## 企业级安全

桌面应用会根据所选连接的权限检查每次工具请求。

- 使用 `connection_id` 选择已保存的连接，由桌面应用在本地读取数据库凭据。
- 工具结果可能包含表结构和数据行。请确认模型服务商接收的数据范围，避免在提示词和查询结果中包含密钥。
- **三级权限模型。** 只读 / 数据读写 / 完全访问三种模式按风险等级管控每个能力，外加连接级覆盖。你可以将任意连接标记为只读，或按操作白名单放行。
- **显式用户确认。** 破坏性操作（DELETE、DROP、TRUNCATE）在策略中标记为 `Ask`。客户端在执行任何破坏性操作前都会弹出显式确认。
- **操作级语句分类。** SQL 在执行前按语句类型解析分类（读 / 写 / 删除 / DDL）。只写工具拒绝 DELETE 语句；删除工具拒绝 DDL。
- **仅本地桥接。** 桥接只绑定 `127.0.0.1`，其他机器无法访问，无需托管服务器、无需管理 API key。

## 工作原理

```
AI 编程助手 (Claude Code / Cursor / OpenCode ...)
    |
    | MCP stdio 协议
    v
@geek-fun/data-studio-mcp   ← 本包（纯 TypeScript）
    |
    | HTTP（仅本机）
    +----------------+----------------+
    v                v                |
dockit:9120    sqlkit:9121            |
(NoSQL bridge)  (SQL bridge)          |
    |                |                |
    v                v                |
Elasticsearch    PostgreSQL           |
MongoDB          MySQL                |
DynamoDB         SQL Server           |
OpenSearch       SQLite               |
```

MCP 服务器是一个轻量的路由层。所有数据库驱动、SSH 隧道和连接管理都在桌面应用中，由应用暴露一个本机 HTTP Bridge（仅 `127.0.0.1`）。MCP 服务器通过各应用的端口文件自动发现正在运行的后端，所以只有正在运行的后端的工具会被暴露。

## 工具参考

所有工具遵循 `data_studio__{app}__{backend}__{action}` 命名规则:**app** 是暴露桥接的桌面应用(`sqlkit` 或 `dockit`),**backend** 是其背后的数据源(`sqlkit`、`es`、`mongo`、`dynamo`)。两个服务器级工具(`data_studio__list_connections`、`data_studio__get_status`)没有 app 段。**用户确认**列标明哪些操作会在你的 AI 客户端中弹出显式确认提示。

运行时实际暴露的工具集合取决于应用的权限模式与已配置的连接——调用 `data_studio__get_status` 可查看当前可用工具。

| 工具 | 后端 | 风险 | 所需权限 | 用户确认 |
|---|---|---|---|---|
| `data_studio__list_connections` | 服务器 | 🟢 安全 | 只读 | 否 |
| `data_studio__get_status` | 服务器 | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dockit__list_connections` | dockit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_databases` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_schemas` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_tables` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__get_schema` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__describe_table` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__explain_query` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_indexes` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_foreign_keys` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_views` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_procedures` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_functions` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_triggers` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__get_table_info` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__get_foreign_keys` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_sessions` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__get_slow_queries` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__list_connections` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__execute_query` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__get_object_ddl` | sqlkit | 🟢 安全 | 只读 | 否 |
| `data_studio__sqlkit__sqlkit__execute_write` | sqlkit | 🟡 提升 | 数据读写 | 否 |
| `data_studio__sqlkit__sqlkit__kill_session` | sqlkit | 🟡 提升 | 数据读写 | 否 |
| `data_studio__sqlkit__sqlkit__grant_privilege` | sqlkit | 🟡 提升 | 数据读写 | 否 |
| `data_studio__sqlkit__sqlkit__revoke_privilege` | sqlkit | 🟡 提升 | 数据读写 | 否 |
| `data_studio__sqlkit__sqlkit__execute_delete` | sqlkit | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__sqlkit__sqlkit__execute_ddl` | sqlkit | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__es__search` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__get_document` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__cat_indices` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__get_mapping` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__cat_aliases` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__get_alias` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__count` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__cluster_health` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__cat_nodes` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__cat_shards` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__list_snapshots` | dockit · Elasticsearch | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__es__index_document` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__update_document` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__create_index` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__put_mapping` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__put_alias` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__update_aliases` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__bulk` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__reindex` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__restore_snapshot` | dockit · Elasticsearch | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__es__delete_document` | dockit · Elasticsearch | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__es__delete_by_query` | dockit · Elasticsearch | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__es__delete_index` | dockit · Elasticsearch | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__es__delete_alias` | dockit · Elasticsearch | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__mongo__list_databases` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__list_collections` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__find` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__collection_stats` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__database_stats` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__server_status` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__repl_set_status` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__shard_status` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__count_documents` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__list_indexes` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__sample_documents` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__distinct` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__get_slow_queries` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__list_users` | dockit · MongoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__mongo__aggregate` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__insert_one` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__update_many` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__create_database` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__create_collection` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__update_document` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__rename_collection` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__clone_collection` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__create_index` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__drop_index` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__insert_many` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__find_one_and_update` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__bulk_write` | dockit · MongoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__mongo__delete_many` | dockit · MongoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__mongo__drop_database` | dockit · MongoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__mongo__drop_collection` | dockit · MongoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__mongo__delete_document` | dockit · MongoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__mongo__truncate_collection` | dockit · MongoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__dynamo__execute_query` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__describe_table` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__list_tables` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__query_table` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__scan_table` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__batch_get_items` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__describe_continuous_backups` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__describe_ttl` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__get_table_metrics` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__list_backups` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__describe_backup` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__describe_limits` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__list_tags` | dockit · DynamoDB | 🟢 安全 | 只读 | 否 |
| `data_studio__dockit__dynamo__execute_write` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__create_item` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__batch_write_items` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__update_item` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__transact_write_items` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__create_gsi` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__update_gsi` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__create_table` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__update_table_config` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__update_ttl` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__update_pitr` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__update_streams` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__restore_table` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__create_backup` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__tag_resource` | dockit · DynamoDB | 🟡 提升 | 数据读写 | 否 |
| `data_studio__dockit__dynamo__execute_delete` | dockit · DynamoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__dynamo__delete_item` | dockit · DynamoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__dynamo__delete_gsi` | dockit · DynamoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__dynamo__delete_table` | dockit · DynamoDB | 🔴 破坏性 | 完全访问 | 是 |
| `data_studio__dockit__dynamo__truncate_table` | dockit · DynamoDB | 🔴 破坏性 | 完全访问 | 是 |
**共 117 个工具。** 只读操作在**只读**模式下自动运行。提升操作（写入、索引/schema 变更）需要**数据读写**权限。破坏性操作（DELETE、DROP、TRUNCATE）需要**完全访问**权限，并始终弹出显式**用户确认**提示。

## 开发

```bash
npm install
npm run build      # 编译 TypeScript
npm test           # 运行单元测试 (vitest)
npm run lint:check # ESLint
```

## 发布

在 `package.json` 中升级版本并合并到 `master`。[发布工作流](https://github.com/geek-fun/data-studio-agent/blob/master/.github/workflows/release-mcp.yml) 会把包发布到 npm（OIDC 可信发布）并创建 tag + GitHub release。

## 许可证

[Apache-2.0](https://github.com/geek-fun/data-studio-agent/blob/master/LICENSE)
