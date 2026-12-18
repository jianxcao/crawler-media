# ADR-0013 受控插件运行时与工作流扩展

状态：Phase 1 已实施（P0–P7 已交付并接入生产路由、WASM 沙箱、生命周期、宿主服务、Module Federation UI 与 CLI；Phase 2 扩展保持关闭）。见[实施状态](../plugins/implementation-status.md)。

设计：[完整方案](../plugins/README.md)。基线 `52522549`，重写旧 `6836a4eb` 的提议。

## 决策

以 WASM Component + 精确版本 WIT 承载第三方后端插件；通过类型化 Hook 和 Provider 扩展 Site、Subscribe、搜索、下载、Transfer、Scrape与通知。前端支持独立React/Vite项目，通过模块联邦加载Config/Page/Dashboard/AppPage，复用宿主前端SDK；简单配置继续使用声明式表单。第一方Check-in和刷流也按同一后端合同及前端合同交付。YAML profile继续服务声明式Site；插件不能任意替换宿主模块。

本提议在实施并验收后扩展 ADR-0002 的“第三方加载器以后再说”，以及 CONTEXT 中第一方编译期插件的范围。按用户明确要求，也扩展 ADR-0007 的“搜索只走 HTTP”：插件可申请 `browser:search` 或 `browser:maintenance`，经实例开关、Site 用途 opt-in、插件授权及实际网络隔离能力检查后调用窄 BrowserSession API。默认仍关闭，不向 guest 开放原始 CDP socket、任意脚本或文件访问。真实 Browser egress 隔离不足时拒绝第三方使用，不能仅凭 URL 拦截宣称沙箱成立。

插件只接收脱敏、有界、带 revision 的数据。Filter/Gate 返回白名单 patch/allow/reject/defer；宿主再次检查权限、生命周期与版本。业务写 import 只接受异步 command 并返回 operation_id，独立 worker 执行原有应用服务；禁止在 guest 线程同步重入其他插件。显式拒绝与 runtime failure 分开；默认插件故障保持宿主行为，Admin 的 closed 策略持久 defer 并有次数/时间上限。

沿 ADR-0008 保留五文件边界：app 管插件配置/授权/操作，subscribe 管下载与刷流容量/榜单/候选，library 管文件/Media/Playback与持久文件操作，jobs 管调度执行，cache 只管可重建响应。Store/Queue 各库仍唯一 writer，读复用现有 ReaderPool，禁止实际 writer 嵌套；guest/网络/文件 IO 期间不持数据库锁或 reader lease。跨库写用持久意图和对账，不宣称原子提交。

下载提交记录 Unknown 并对账，不按超时盲目重发。刷流预算是磁盘占用，容量预留与归属同库更新，foreign任务不能认领；delete-task保留文件且不释放磁盘预算。删除文件复用带身份/版本证据的宿主持久操作；ADR-0012 的 Library removal 保留磁盘字节，不能写成回收站。Library删除立即取消相关插件调用，迟到结果不能发布。

运行时采用有界同步池、每调用独立实例、内存和fuel限制、epoch墙钟期限、宿主IO deadline。超时不等于线程已经结束，实际退出前不释放容量。禁用/升级先关闭新准入并drain，处理不确定副作用后才确认完成；精确ABI和state schema不匹配拒绝，没有旧Bus/Downloader适配、双MAJOR或自动数据库/KV迁移。

## 插件不使用密钥

首次上线采用无插件密钥的设计。此决定覆盖早期设计、实施计划和审查记录中的相反要求。后续开发和审查遇到以下功能，应删除相关实现和依赖，不新增入口、兼容字段或迁移逻辑。

- **发布与安装**　删除仓库和插件包的公私钥、签名与验签、指纹、密钥导入与撤销、信任库及 CLI 签名命令。官方仓库与自定义仓库遵循同一规则。
- **插件配置**　删除密钥字段、写入动作、保存状态、专用存储和表单。不得将凭据改存到普通配置、KV、Blob 或日志中。
- **插件端点**　删除委托密钥、相关身份和授权路径。端点复用宿主登录主体，继续检查当前权限、对象范围及插件授权。
- **清理范围**　同步清理初始建表定义、API 和 SDK 类型、脚手架、文案、示例及依赖上述功能的测试。缺少密钥功能是预期行为，发现残留时按删除处理。

包和资产仍校验 SHA-256。摘要只用于比对内容，不能证明发布者身份。宿主的登录认证、Site 和 Downloader 凭据、出站隔离、幂等请求标识、KV 键均保留。插件 UI 信任仍由管理员按包摘要单独确认。代码清理进度见[实施状态](../plugins/implementation-status.md)。

## 安装与运行边界

安装前校验包哈希/manifest/world/权限以及全部UI资产，默认停用。联邦UI是同页面受信任JS，Admin 经重新鉴权按包 digest 确认信任；不加载Member UI，不把后端WASM隔离扩展到浏览器。SDK调用保留插件来源并复查grants；恶意同页面JS可绕开SDK使用当前用户可用的原生API，因此UI授权是当前账号级信任，不能承诺插件权限沙箱。管理API仅Admin，业务endpoint鉴权继承调用主体。后端凭据由宿主注入，不提供明文读取API。可靠业务事件采用所属库outbox，至少一次投递，插件按event_id去重；高频进度允许明确的best-effort。

UI 构建产物随包同源托管，动态import/chunk/CSS复用现有HttpOnly mc_session Cookie，加载前核对Cookie主体与页面用户一致，不另设资源登录机制，不能依赖Bearer请求封装或把token放URL。UI合同和React共享版本精确匹配；升级/账号切换使旧SDK失效并完整重载文档，不声称能卸载任意已执行JS。详细协议与职责见[前端设计](../plugins/frontend.md)。

## 理由与代价

需求已包含第三方自定义Site、全流程干预、CDP搜索、签到和刷流，纯无载荷Hook无法满足。WASM缩小插件可访问能力，但Browser、Downloader和HTTP必须各自具有真实出站边界，不能从“guest无socket”推导所有间接IO安全。

运行时、WIT、Browser egress、持久命令和UI增加构建与维护成本；先交付小的可验收垂直流程，再开放业务写和网络能力。选定工具链和版本必须用实际生成绑定、打包样例与macOS/Linux构建验证，旧方案样例不作为通过证据。

备选：仅原生扩展无法支持第三方独立分发；内嵌脚本需要另一套沙箱；dlopen缺少隔离；外部服务可作为后续独立可信集成，不作为本版运行时。
