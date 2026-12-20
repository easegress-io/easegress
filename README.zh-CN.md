# Easegress V3

Easegress 使用 Rust 网关连接 AI 应用、模型、工具和普通服务。
桌面控制台与企业数据面共用配置快照、策略引擎和流量实现。

## 本地运行

```sh
cargo run -p eg --features wasm -- up
```

控制台地址为 `http://127.0.0.1:19080`，网关地址为 `http://127.0.0.1:19081`。
CLI 会输出管理员令牌文件的位置。
在控制台登录后，添加模型或服务，并为应用签发任务令牌。
桌面应用会自动解锁自己的本地工作区。

```sh
make desktop
```

## 配置与接入

四个核心对象为 `Listener`、`Target`、`Policy` 和 `Flow`。
路由把请求连接到目标或流程图。
完整候选配置经过编译后才能发布。
发布会比较当前版本，避免旧的验证报告覆盖新的配置。
已开始的请求保留原有快照。
预算消费、任务撤销和审批状态独立于配置回滚。

```sh
cargo run -p eg --features wasm -- check examples/personal.yaml
cargo run -p eg --features wasm -- up --config examples/personal.yaml --capture-bodies
```

真实上游密钥通过 `keyring:NAME` 或 `env:NAME` 引用。
应用使用独立的短期任务令牌。
管理员 MCP 接口位于控制端口的 `/api/mcp`，工具聚合接口位于网关端口的 `/mcp`。
工具目标支持 HTTP 和 stdio MCP 服务。
客户端接入会生成私有备份，恢复时会检查配置是否被外部修改。

## 企业集群

`--enterprise` 要求候选配置通过 Twin 验证并获得明确批准后才能发布。
`--redis-url-env VARIABLE --namespace NAME` 在节点间共享任务、预算、请求额度、撤销和工具审批。
`--control-plane URL --provider-token env:VARIABLE` 跟随控制面的已批准快照。
`--kubernetes-snapshot NAMESPACE/NAME` 读取 Kubernetes 中的配置资源。
`--otlp-endpoint URL/v1/traces` 导出决策轨迹。
管理员接口绑定到回环地址，可通过 Kubernetes 端口转发访问。

## 验证

```sh
make fmt
make vet
make test
make integration_test
REDIS_SERVER=/path/to/redis-server python3 tests/distributed.py
```

完整桌面和企业使用流程见[验收要求](docs/acceptance.md)。
开发约定见 [AGENTS.md](AGENTS.md)。

集群部署、配置发布和沙箱出站限制见 [Kubernetes 部署文档](deployments/kubernetes/README.md)。

系统代理接入、HTTPS 私密分享和 Recipe 安装见[桌面集成说明](docs/desktop-integration.md)。
企业登录与角色配置见 [OIDC 单点登录](docs/enterprise-sso.md)。
