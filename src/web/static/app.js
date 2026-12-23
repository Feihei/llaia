// CodeMirror instances must live OUTSIDE the Alpine component data: Alpine
// deep-proxies reactive objects, and method calls through the proxy seed
// proxied references into CodeMirror's internal chunk tree, which breaks its
// identity assumptions (lines get detached from their leaf) and corrupts the
// document on the next edit (duplicated lines that cannot be deleted).
const cmCache = { config: null, cron: null, mcp: null, gens: {} };

function llaiaApp() {
  return {
    tab: 'config',
    token: localStorage.getItem('llaia_token') || '',
    // auth state: unchecked / checking / passed / failed
    authed: false,
    authing: false,
    authError: '',
    // chat
    inputText: '',
    busy: false,
    uploaded: [],
    // 实例面板（ADR-0032 T7）：消息按实例分桶，activeInstance 决定当前显示的桶。
    // messages 升级为 getter/setter（桶切换 + WS 派发路由），旧的 this.messages
    // 调用点零改动——读写都落在当前桶上。
    activeInstance: 'main',
    buckets: { main: [] },
    routingInstance: null, // WS 事件派发中的目标桶名（后台实例事件不顶掉当前面板）
    instances: [],         // /api/instances：rail 数据（活跃实例 + dormant 任务线）
    perBusy: {},           // instance 名 → turn 是否在跑；busy 是当前面板的投影
    // turn 进行中的消息队列（每实例最多 1 条；设计见 docs/specs/2026-10-14-message-queue-design.md）
    perQueue: {},          // instance 名 → { text, images:[path], ts }：待 turn 结束自动发送的排队消息
    // 聊天历史是否已回放过（restoreChat 的幂等标记）。
    // 不能用 messages.length 代替：审批卡片可能先于回放落进消息流（WS 事件/刷新恢复），
    // 那样会误判成"已回放"，整个历史就再也不回放了。
    chatLoaded: false,
    get messages() {
      const name = this.routingInstance || this.activeInstance;
      if (!this.buckets[name]) this.buckets[name] = [];
      return this.buckets[name];
    },
    set messages(v) {
      this.buckets[this.routingInstance || this.activeInstance] = v;
    },
    // WS 未就绪时的待发送帧队列（连上按序补发，见 flushOutbox）
    outbox: [],
    // ---- 消息队列派生态（docs/specs/2026-10-14-message-queue-design.md）----
    get queue() { return this.perQueue[this.activeInstance] || null; },
    // Send 置灰 = 队列占用 || 无内容；busy 只决定点击走入队还是直发，不参与禁用判定
    get sendDisabled() { return !!(this.perQueue[this.activeInstance]) || (!this.inputText.trim() && this.uploaded.length === 0); },
    // todo (ADR-0024, read-only display; v1 no click-to-toggle from UI)
    todos: [],
    // 环境探测（P6，只读展示）
    env: '',
    envError: '',
    doctorChecks: [],
    doctorRunning: false,
    // 微信卡片登录进度（轮询 /api/channels/wechat/login；视图由 WechatChannel 写入）
    wechatLogin: { status: '', qr_image: '', message: '' },
    _todoTimer: null,
    _wechatTimer: null,
    ws: null,
    // config
    cfg: { runtime:{}, log:{}, provider:{}, model:{}, agent:{}, webui:{}, channels:{qq:{},telegram:{},dingtalk:{},wechat:{},mail:{},feishu:{}}, tools:{terminal:{whitelist:[]},search:{},tts:{},image_gen:{}} },
    compatOpen: {},
    // thinking 面板开合状态（pid.alias → bool），与 m.thinking 配置段存在性解耦：
    // 已配置的模型也能折叠面板而不丢配置（旧实现把两者绑死，配置过的模型永远收不起来）。
    thinkingOpen: {},
    configSection: 'runtime',
    // 支持的 channel 卡片元数据（参数表单由这些字段驱动渲染）。
    // 顺序即展示顺序；WebUI 另有独立卡片、永远排在最前。
    channelCards: [
      {
        key: 'qq', icon: '💬', title: 'QQ',
        desc: 'QQ Open Platform bot (QR or manual login), long polling, no public callback needed.',
        fields: [
          { name: 'app_id', label: 'app_id' },
          { name: 'app_secret', label: 'app_secret', password: true },
          { name: 'confirm_mode', label: 'confirm_mode', placeholder: 'none' },
          { name: 'owner_openid', label: 'owner_openid', placeholder: 'optional cron push target' },
        ],
      },
      {
        key: 'telegram', icon: '✈️', title: 'Telegram',
        desc: 'BotFather bot + long polling, no public callback needed.',
        fields: [
          { name: 'bot_token', label: 'bot_token', password: true },
          { name: 'allow_chat_id', label: 'allow_chat_id', type: 'number', placeholder: '0 = no restriction' },
          { name: 'owner_chat_id', label: 'owner_chat_id', type: 'number', placeholder: '0 = fall back to allow_chat_id' },
          { name: 'api_base', label: 'api_base', placeholder: 'https://api.telegram.org' },
        ],
      },
      {
        key: 'dingtalk', icon: '📌', title: 'DingTalk',
        desc: 'DingTalk Open Platform bot + Stream Mode WebSocket, no public callback needed.',
        fields: [
          { name: 'client_id', label: 'client_id' },
          { name: 'client_secret', label: 'client_secret' },
          { name: 'allow_staff_id', label: 'allow_staff_id', placeholder: 'empty = no restriction' },
          { name: 'api_base', label: 'api_base', placeholder: 'https://api.dingtalk.com' },
        ],
      },
      {
        key: 'wechat', icon: '🟢', title: 'WeChat',
        desc: 'WeChat ClawBot (ilink bot): enable, save, restart — the login QR appears on this card. Long polling, no public callback needed.',
        fields: [
          { name: 'allow_user_id', label: 'allow_user_id', placeholder: 'empty = no restriction' },
          { name: 'owner_user_id', label: 'owner_user_id', placeholder: 'optional cron push target' },
          { name: 'base_url', label: 'base_url', placeholder: 'https://ilinkai.weixin.qq.com' },
          { name: 'cdn_base_url', label: 'cdn_base_url', placeholder: 'https://novac2c.cdn.weixin.qq.com/c2c' },
        ],
      },
      {
        key: 'feishu', icon: '🚀', title: 'Feishu / Lark',
        desc: 'Feishu / Lark event subscription over a long connection (WebSocket, no public callback).',
        fields: [
          { name: 'app_id', label: 'app_id' },
          { name: 'app_secret', label: 'app_secret', password: true },
          { name: 'allow_open_id', label: 'allow_open_id', placeholder: 'empty = no restriction' },
          { name: 'mention_only', label: 'mention_only (in groups, reply only when @-mentioned)', type: 'checkbox' },
          { name: 'api_base', label: 'api_base', placeholder: 'https://open.feishu.cn/open-apis' },
          { name: 'ws_base', label: 'ws_base', placeholder: 'https://open.feishu.cn' },
        ],
      },
      {
        key: 'mail', icon: '✉️', title: 'Mail',
        desc: 'IMAP inbox + SMTP sender (personal assistant entry, single-user lock).',
        fields: [
          { name: 'imap_server', label: 'imap_server', placeholder: 'imap.gmail.com' },
          { name: 'imap_port', label: 'imap_port', type: 'number', placeholder: '993' },
          { name: 'imap_user', label: 'imap_user' },
          { name: 'imap_pass', label: 'imap_pass', password: true },
          { name: 'smtp_server', label: 'smtp_server', placeholder: 'smtp.gmail.com' },
          { name: 'smtp_port', label: 'smtp_port', type: 'number', placeholder: '465' },
          { name: 'smtp_user', label: 'smtp_user', placeholder: 'empty = reuse imap_user' },
          { name: 'smtp_pass', label: 'smtp_pass', password: true, placeholder: 'empty = reuse imap_pass' },
          { name: 'poll_interval_secs', label: 'poll_interval_secs', type: 'number', placeholder: '30' },
          { name: 'mailbox', label: 'mailbox', placeholder: 'INBOX' },
          { name: 'owner_email', label: 'owner_email', placeholder: 'respond to this address only (empty is risky)' },
          { name: 'from_name', label: 'from_name', placeholder: 'LLAIA' },
          { name: 'mark_seen', label: 'mark_seen (mark as read after processing)', type: 'checkbox' },
          { name: 'max_attachment_mb', label: 'max_attachment_mb', type: 'number', placeholder: '10' },
        ],
      },
    ],
    rawToml: '',
    rawMsg: '',
    // about
    status: null,
    restarting: false,
    restartMsg: '',
    shuttingDown: false,
    shutdownMsg: '',
    // serve 冷启动后老页面仍跑旧 JS 的提示条（checkBuildFreshness 置位）
    buildStale: false,
    // 本页首次连上时锁定的进程启动时刻（undefined = 尚未取到基线）。
    // 只在**页面存活期内**变号才算过时：serve 每次冷启动都会自动开新页面，
    // 那份 JS 就是新进程发的，跨页面留存基线（旧实现用 localStorage）必然每次启动误报。
    serverStartedAt: undefined,
    // update check
    updateCheckInfo: null,
    checkingUpdate: false,
    // stats (plan.md W3)
    stats: null,
    statsError: '',
    statsLoading: false,
    // cron
    cronSection: 'tasks',
    cronTasks: [],
    cronHistory: [],
    cronRaw: '',
    cronMsg: '',
    cronRawMsg: '',
    // mcp
    mcpSection: 'servers',
    mcpServers: [],
    mcpOpen: {},
    mcpRaw: '',
    mcpMsg: '',
    mcpRawMsg: '',
    mcpTesting: null,
    // skills
    skills: [],
    skillMsg: '',
    skillEditing: null,
    skillContent: '',
    skillContentMsg: '',
    // uploads（H5 手动清理：入站附件列表 + 逐个删除，零自动回收）
    uploads: [],
    uploadsTotal: 0,
    uploadsDir: '',
    uploadsMsg: '',
    // per-agent fallback draft (dropdown selection before "Add")
    fallbackDraft: {},
    // 模型探测（P5 W2，P8 复用于 Models 选项卡的添加流：probe 结果按 provider 缓存）
    probing: null,
    probeMsg: {},
    probeModels: {},
    // 单模型可用性探测：key = model 目录 id，值 ''=未测 / 'ok'=可用 / 'error: <msg>'=不可用。
    // 注意：状态 map 用 probeStatus，不能叫 probeModel——与方法 probeModel() 同名会互相覆盖
    //（同 runProbe/probeModels 的冲突，见上）。
    probeStatus: {},
    probeModelBusy: {},
    // Models 选项卡（P8）：过滤条 + 卡片网格 + 添加流
    modelFilter: { provider: '', kind: '', multimodal: false },
    // Providers / Models 卡片名字过滤（大小写不敏感子串命中，命中才显示卡片）
    providerNameFilter: '',
    modelNameFilter: '',
    // 瀑布流列数（resize 跟随）：卡片按索引轮转固定分列，位置与高度解耦，
    // 任一卡片展开/折叠 thinking 只影响自己所在列，不会像 CSS columns 那样整页重新分列
    modelColCount: Math.min(3, Math.max(1, Math.floor(window.innerWidth / 420))) || 1,
    addModelOpen: false,
    addModelDraft: { provider: '', id: '', model: '', kind: 'chat', size: '', multimodal: false, context_size: '', max_tokens: '' },
    // 会话历史（P5 W1）
    sessions: [],
    selectedSession: null,
    sessionDetail: null,
    sessionMsg: '',
    // 消息级归档（卫生工具）：把当前查看会话中早于 archiveDays 天的消息搬进 archived 接收线
    archiveDays: 30,
    // 消息管理模式：勾选单条/多条后删除（仅清理历史，不影响 live context / token 预算）
    manageMode: false,
    delSel: [],

    async init() {
      // 标记已成功进入初始化，供 index.html 的启动失败兜底检测使用
      window.__llaiaBooted = true;
      // 消息队列：刷新后从 localStorage 恢复（busy 回填见 loadInstances）
      this.restoreQueue();
      // 左栏宽度记忆：拖拽调整（startRailResize），钳制 140–420px。
      // refs 在 init 时点未保证就绪，nextTick 后再取
      this.$nextTick(() => {
        try {
          const w = parseInt(localStorage.getItem('llaia_rail_width'), 10);
          if (w >= 140 && w <= 420 && this.$refs.rail) {
            this.$refs.rail.style.flex = `0 0 ${w}px`;
            this.$refs.rail.style.width = `${w}px`;
          }
        } catch (_) {}
      });
      // prefer URL query token, then localStorage
      const urlParams = new URLSearchParams(location.search);
      const urlToken = urlParams.get('token');
      if (urlToken) {
        this.token = urlToken;
        localStorage.setItem('llaia_token', urlToken);
      }
      // verify if token exists, otherwise show login
      if (this.token) {
        await this.verifyToken();
        // 默认进入 Config 页时，自动拉取配置
        if (this.authed && this.tab === 'config') {
          this.switchConfig();
        }
        // 规划后执行（ADR-0024）：只读轮询当前会话 todo 清单
        if (this.authed) {
          this.loadTodos();
          this._todoTimer = setInterval(() => this.loadTodos(), 5000);
          // ask_user（ADR-0022）：只读轮询待回答问题
          this.loadQuestions();
          this._questionTimer = setInterval(() => this.loadQuestions(), 5000);
          // 审批卡片对账心跳（与 questions 同款）：live 事件只进发起连接且可能丢
          // （后台标签页冻结断 WS、中途重连、丢帧），5s 轮询 /api/approvals 兜底补卡
          this.loadApprovals();
          this._approvalTimer = setInterval(() => this.loadApprovals(), 5000);
          // 后台标签页被浏览器冻结期间的事件全部迟到：切回前台立即对账一次
          document.addEventListener('visibilitychange', () => {
            if (!document.hidden && this.authed && this.chatLoaded) {
              this.loadApprovals();
              this.loadQuestions();
            }
          });
          // 环境探测（P6）：变化低频，登录时加载一次 + 手动刷新
          this.loadEnv();
          // 实例 rail（ADR-0032 T7）：登录即拉一次，之后在 done/切换时刷新
          this.loadInstances();
          // 微信卡片：低频轮询登录进度（二维码只在等扫码期有意义；端点只读、开销极小）
          this.pollWechatLogin();
          this._wechatTimer = setInterval(() => this.pollWechatLogin(), 2500);
        }
      }
    },
    async loadEnv() {
      try {
        const r = await this.apiFetch('/api/env');
        if (r.ok) {
          const j = await r.json();
          this.env = j.env || '';
          this.envError = this.env ? '' : 'probe returned nothing — press Refresh';
        } else {
          this.envError = 'env lookup failed: HTTP ' + r.status;
        }
      } catch (e) { this.envError = 'env lookup failed: ' + e; }
    },
    async refreshEnv() {
      try {
        const r = await this.apiFetch('/api/env/refresh', { method: 'POST' });
        if (r.ok) {
          const j = await r.json();
          this.env = j.env || '';
          this.envError = this.env ? '' : 'reprobe returned nothing';
        } else {
          this.envError = 'reprobe failed: HTTP ' + r.status;
        }
      } catch (e) { this.envError = 'reprobe failed: ' + e; }
    },
    async pollWechatLogin() {
      // 非致命：网络抖动/未登录时保持上一次状态（status 为空则卡片块整体隐藏）
      try {
        const r = await this.apiFetch('/api/channels/wechat/login');
        if (r.ok) this.wechatLogin = await r.json();
      } catch (e) { /* 静默跳过，下轮补上 */ }
    },
    async loadTodos() {
      try {
        const r = await this.apiFetch('/api/todos');
        if (r.ok) {
          const j = await r.json();
          this.todos = j.todos || [];
        }
      } catch (e) { /* 非致命：UI 静默跳过 */ }
    },

    // ---- 问题卡片（ADR-0022）：待回答问题 / 作答 ----
    // 卡片本体来自 WS 的 question 事件；本方法做两件事：补齐刷新后丢失的卡片、
    // 把已在别处（CLI /answer 文本命令）解析掉但本地仍 pending 的卡片置为已答。
    async loadQuestions() {
      if (!this.authed) return;
      try {
        const r = await this.apiFetch('/api/questions');
        if (!r.ok) return;
        const j = await r.json();
        const pendings = j.questions || [];
        const alive = new Set(pendings.map(q => q.id));
        for (const q of pendings) {
          const inst = q.instance || 'main';
          this.routingInstance = inst;
          try {
            if (!this.messages.some(m => m.role === 'question' && m.id === q.id)) {
              this.messages.push({
                role: 'question',
                id: q.id,
                question: q.question,
                choices: q.choices || [],
                instance: inst,
                state: 'pending',
                custom: '',
              });
            }
          } finally { this.routingInstance = null; }
        }
        for (const name of Object.keys(this.buckets)) {
          this.routingInstance = name;
          try {
            for (const m of this.messages) {
              if (m.role === 'question' && m.state === 'pending' && !alive.has(m.id)) m.state = 'answered';
            }
          } finally { this.routingInstance = null; }
        }
      } catch (e) { /* 非致命：卡片保持 live 流状态 */ }
      this.updateTitle();
    },
    // 作答：不新增协议，只是把 /answer <id> <text> 变成一次点击
    //（chat 帧文本走同一条 slash → Resume 续跑通路，与审批卡片 → /ok 同哲学）。
    answerQuestion(m, text) {
      const ans = (text || '').trim();
      if (m.state !== 'pending' || !ans) return;
      const inst = m.instance || this.activeInstance;
      const frame = { type: 'chat', text: '/answer ' + m.id + ' ' + ans, instance: inst };
      if (this.wsOpen()) {
        this.ws.send(JSON.stringify(frame));
        this.perBusy[inst] = true; // 解析后会启动续跑 turn（与手敲 /answer 一致）
        this.syncBusy();
      } else {
        this.outbox.push(frame);
        if (this.authed) this.connectWs();
      }
      m.answered = ans;
      m.state = 'answered';
      this.scrollBottom();
    },

    // ---- 审批卡片（P7）：待审批列表 / 批准 / 拒绝 ----
    // 卡片本体来自 WS 的 approval 事件；本方法只做两件事：补齐刷新后丢失的卡片、
    // 把已在别处（CLI/QQ 文本命令）解析掉的卡片置为失效，避免点了没反应。
    // 标签页标题标记待处理卡片数：后台标签页看不到聊天流，标题栏 ⚠ 是唯一显眼信号
    //（冻结的页面不执行 JS，但解冻后第一次对账就会刷新标题）。由 loadApprovals /
    // loadQuestions 的 5s 心跳持续刷新，无需在每个状态变更点单独调用。
    updateTitle() {
      if (this._baseTitle === undefined) this._baseTitle = document.title;
      const pending = Object.values(this.buckets).flat()
        .filter(m => (m.role === 'approval' || m.role === 'question') && m.state === 'pending')
        .length;
      document.title = pending ? `⚠ ${pending} awaiting — Llaia` : this._baseTitle;
    },
    async loadApprovals() {
      if (!this.authed) return;
      try {
        const r = await this.apiFetch('/api/approvals');
        if (!r.ok) return;
        const j = await r.json();
        const pendings = j.approvals || [];
        // incomplete：本轮有实例锁被占而跳过扫描，空表 ≠ 无 pending——跳过 stale
        // 标记只做补卡，否则会把活卡片误标 "already resolved elsewhere"
        const alive = new Set(pendings.map(a => a.id));
        // T7：卡片按实例归属补进各自的面板桶（id 全局唯一，alive 判定跨桶成立）
        for (const a of pendings) {
          const inst = a.instance || 'main';
          this.routingInstance = inst;
          try {
            if (!this.messages.some(m => m.role === 'approval' && m.id === a.id)) {
              this.messages.push({
                role: 'approval',
                id: a.id,
                tool_name: a.tool_name,
                summary: a.summary,
                within_workspace: a.within_workspace,
                grant_label: a.grant_label || null,
                instance: inst,
                state: 'pending',
              });
            }
          } finally { this.routingInstance = null; }
        }
        if (!j.incomplete) {
          for (const name of Object.keys(this.buckets)) {
            this.routingInstance = name;
            try {
              for (const m of this.messages) {
                if (m.role === 'approval' && m.state === 'pending' && !alive.has(m.id)) m.state = 'stale';
              }
            } finally { this.routingInstance = null; }
          }
        }
        this.scrollBottom();
      } catch (e) { /* 非致命：卡片保持 live 流状态 */ }
      this.updateTitle();
    },
    // 批准/拒绝：按钮不新增协议，只是把 /ok <id> [session|always] / /deny <id>
    // 变成一次点击（后端把该帧翻译成同样的斜杠命令，走同一条 Resume 续跑通路）。
    resolveApproval(m, approve, scope = 'once') {
      if (m.state !== 'pending') return;
      // 审批注册在哪个实例的 gate 上就回哪个实例（卡片自带归属；旧卡片退回当前面板）
      const inst = m.instance || this.activeInstance;
      const frame = { type: 'approval', id: m.id, approve: !!approve, instance: inst };
      if (approve && scope && scope !== 'once') frame.scope = scope;
      if (this.wsOpen()) {
        this.ws.send(JSON.stringify(frame));
        this.perBusy[inst] = true; // 解析后会启动续跑 turn（与手敲 /ok 一致）
        this.syncBusy();
      } else {
        // 与聊天帧同款队列：断线时先存着，连同 outbox 一起补发。
        // 不能走 queueFrame：它会插一条 [queued] 提示气泡，而卡片本身已表达意图。
        this.outbox.push(frame);
        if (this.authed) this.connectWs();
      }
      m.state = approve ? 'approved' : 'denied';
      if (approve && scope && scope !== 'once') m.remember = scope;
      this.scrollBottom();
    },

    // ---- 聊天左侧栏：活跃会话线（ADR-0031 WebUI 侧通路） ----
    async switchChat() {
      if (!this.confirmLeaveRawActive()) return;
      this.tab = 'chat';
      this.loadInstances();
      // 面板空（页面刚加载/刷新过）时回放当前线尾部，恢复思考块与工具信息
      if (!this.chatLoaded) await this.restoreChat();
      // 回放之后再补审批/问题卡片：pending 存在服务端内存里，刷新/换设备后 live 事件流已断
      this.loadApprovals();
      this.loadQuestions();
    },
    // 页面（重）进入时回放当前线尾部：chat 面板本身是纯 live 流（WS 连接无历史回放），
    // 离开再回来只剩新事件。这里拉 session 详情（含 reasoning + tool_calls + tool 结果）
    // 渲染尾部 40 条；busy 时跳过（turn 中抢不到 agent 锁，请求会挂住）。
    async restoreChat() {
      if (this.busy || !this.authed || this.chatLoaded) return;
      try {
        const lr = await this.apiFetch('/api/session-lines');
        if (!lr || !lr.ok) return;
        const lj = await lr.json();
        const uuid = lj.current && lj.current.session_uuid;
        if (!uuid) return;
        const r = await this.apiFetch('/api/sessions/' + encodeURIComponent(uuid));
        if (!r.ok) return;
        const j = await r.json();
        for (const m of ((j.messages || []).slice(-40))) {
          if (m.role === 'user') this.messages.push({ role: 'user', text: m.content });
          else if (m.role === 'assistant') this.messages.push({ role: 'assistant', text: m.content, reasoning: m.reasoning_content || '', tool_calls: m.tool_calls || [], streaming: false });
          else if (m.role === 'tool' && m.content) this.messages.push({ role: 'tool', text: 'tool', output: m.content });
        }
        this.chatLoaded = true;
        this.scrollBottom(true);
      } catch (e) { /* 非致命：回放失败保持空聊天流 */ }
    },
    // ---- 实例 rail（ADR-0032 T7）：注册实例 + dormant 任务线，点击切换面板 ----
    async loadInstances() {
      // turn 中 /api/instances 用 try_lock 不会挂（busy 实例照常列出），无需短路
      if (!this.authed) return;
      try {
        const r = await this.apiFetch('/api/instances');
        if (!r.ok) return;
        const j = await r.json();
        this.instances = j.instances || [];
        // busy 回填（规格 §3.1）：刷新/断线丢掉的 perBusy 以服务端为准——否则恢复的
        // 队列永远等不到自己的 done。turn 已结束且队列非空 → 取回输入框当草稿
        // （「turn 没在跑就不存在排队理由」），不补发（done 已错过）。
        for (const it of this.instances) {
          const was = this.perBusy[it.name];
          // busy_reason 三态里只有 "running a turn" 表示回合在跑；"waiting for
          // approval"/"waiting for an answer" 是 deferred 回合结束后的等人决策态——
          // 把它们灌进 perBusy 会让审批/问题卡片的 :disabled="busy" 永久禁用，
          // 用户只能 steer 文本命令（2026-10-16 灰按钮根因）。
          const running = it.busy === 'running a turn';
          this.perBusy[it.name] = running;
          if (was === undefined && !running && this.perQueue[it.name]) {
            if (it.name === this.activeInstance) this.dequeueToDraft(it.name);
            // 后台实例留队列，切到该面板时由 switchInstance 补查取回
          }
        }
        this.syncBusy();
        // rail 上已消失的实例：孤儿队列键静默丢弃（规格 §3.5）
        const seen = new Set(this.instances.map(i => i.name));
        let pruned = false;
        for (const k of Object.keys(this.perQueue)) {
          if (!seen.has(k)) { delete this.perQueue[k]; pruned = true; }
        }
        if (pruned) this.persistQueue();
      } catch (e) { /* 非致命：rail 保持上次内容 */ }
    },
    syncBusy() { this.busy = !!this.perBusy[this.activeInstance]; },
    async switchInstance(name) {
      if (name === this.activeInstance) return;
      this.activeInstance = name;
      this.syncBusy();
      const inst = this.instances.find(i => i.name === name);
      // dormant 线：先发 open 帧唤醒（后端按需 spawn，幂等；turn 不开）
      if (inst && inst.dormant && this.wsOpen()) {
        this.ws.send(JSON.stringify({ type: 'open', instance: name }));
      }
      // 空桶回放该线尾部（只读填充 UI；agent 上下文的回灌在 spawn 时由后端做）
      if ((this.buckets[name] || []).length === 0 && inst && inst.session_uuid) {
        await this.restoreInstanceChat(name, inst.session_uuid);
      }
      // 队列补查（规格 §1）：切到「队列存在但已不在跑」的面板 → 立即取回输入框
      if (this.perQueue[name] && !this.perBusy[name]) this.dequeueToDraft(name);
      this.scrollBottom(true);
    },
    async restoreInstanceChat(name, uuid) {
      try {
        const r = await this.apiFetch('/api/sessions/' + encodeURIComponent(uuid));
        if (!r.ok) return;
        const j = await r.json();
        const b = this.buckets[name] || (this.buckets[name] = []);
        for (const m of ((j.messages || []).slice(-40))) {
          if (m.role === 'user') b.push({ role: 'user', text: m.content });
          else if (m.role === 'assistant') b.push({ role: 'assistant', text: m.content, reasoning: m.reasoning_content || '', tool_calls: m.tool_calls || [], streaming: false });
          else if (m.role === 'tool' && m.content) b.push({ role: 'tool', text: 'tool', output: m.content });
        }
        this.scrollBottom(true);
      } catch (e) { /* 非致命：回放失败保持空聊天流 */ }
    },
    // 新建任务实例：名字镜像后端 valid_instance_name（web.rs）做前端预检，
    // 实际 spawn 复用 open 帧的按需通路（幂等，后端失败会回 Side 错误进桶）。
    async createInstance() {
      const name = (prompt('New task instance name (letters / digits / - _ .):') || '').trim();
      if (!name) return;
      if (name.length > 64 || name.startsWith('.') || /[/\\:*?"<>|]/.test(name)) {
        alert('Invalid instance name: 1-64 chars, no path separators or leading dots');
        return;
      }
      if (name === this.activeInstance) return;
      this.activeInstance = name;
      this.syncBusy();
      if (!this.buckets[name]) this.buckets[name] = [];
      if (this.wsOpen()) {
        this.ws.send(JSON.stringify({ type: 'open', instance: name }));
      }
      // open 帧是 WS 异步处理，立即拉取可能赶在 spawn 落注册表之前：轻量重试等它出现
      for (let i = 0; i < 8; i++) {
        await this.loadInstances();
        if (this.instances.some(x => x.name === name)) break;
        await new Promise(r => setTimeout(r, 250));
      }
      this.scrollBottom(true);
    },

    // ---- 会话历史（P5 W1） ----
    async switchSessions() {
      if (!this.confirmLeaveRawActive()) return;
      this.tab = 'sessions';
      if (this.sessions.length === 0) await this.loadSessions();
    },
    async loadSessions() {
      // turn 中 /api/sessions 抢不到 agent 锁，请求会一直挂着：短路不发，提示用户稍后再试
      if (this.busy) {
        this.sessionMsg = 'Agent turn in progress — try again after it finishes.';
        return;
      }
      try {
        const r = await this.apiFetch('/api/sessions?limit=200');
        if (r.ok) {
          const j = await r.json();
          this.sessions = j.sessions || [];
          this.sessionMsg = '';
        }
      } catch (e) {
        this.sessionMsg = 'Failed to load sessions: ' + e.message;
      }
    },
    async archiveOlder() {
      const uuid = this.selectedSession;
      if (!uuid) return;
      const days = Math.max(1, parseInt(this.archiveDays, 10) || 30);
      if (!confirm('Move this session\'s messages older than ' + days + ' day(s) into a dedicated archived session? This session stays active (no new line, live context untouched). The archived messages remain viewable / exportable — delete that archived session to purge them.')) return;
      try {
        const r = await this.apiFetch('/api/sessions/' + encodeURIComponent(uuid) + '/archive-older?days=' + days, { method: 'POST' });
        if (r.ok) {
          const j = await r.json();
          await this.openSession(uuid); // 刷新右侧：旧消息已移走
          await this.loadSessions(); // 左栏出现（或加长）archived 接收线；两步都会清 sessionMsg，提示放最后
          this.sessionMsg = 'Archived ' + j.moved + ' message(s) older than ' + days + ' day(s) into a separate archived session.';
        } else {
          this.sessionMsg = 'Archive failed: ' + r.status;
        }
      } catch (e) {
        this.sessionMsg = 'Archive failed: ' + e.message;
      }
    },
    async openSession(uuid) {
      if (this.busy) {
        this.selectedSession = uuid;
        this.sessionMsg = 'Agent turn in progress — try again after it finishes.';
        return;
      }
      this.selectedSession = uuid;
      try {
        const r = await this.apiFetch('/api/sessions/' + encodeURIComponent(uuid));
        if (r.ok) {
          this.sessionDetail = await r.json();
          this.sessionMsg = '';
        } else if (r.status === 404) {
          this.sessionDetail = null;
          this.sessionMsg = 'Session not found (deleted?)';
          await this.loadSessions();
        } else {
          this.sessionMsg = 'Failed to load session: ' + r.status;
        }
      } catch (e) {
        this.sessionMsg = 'Failed to load session: ' + e.message;
      }
    },
    async deleteSession(uuid) {
      if (!confirm('Delete this session permanently? Messages and tool calls will be removed from sessions.db. The live conversation context is NOT affected.')) return;
      try {
        const r = await this.apiFetch('/api/sessions/' + encodeURIComponent(uuid), { method: 'DELETE' });
        if (r.ok) {
          this.sessionDetail = null;
          this.selectedSession = null;
          await this.loadSessions();
        } else {
          this.sessionMsg = 'Delete failed: ' + r.status;
        }
      } catch (e) {
        this.sessionMsg = 'Delete failed: ' + e.message;
      }
    },
    async exportSession(uuid) {
      try {
        const r = await this.apiFetch('/api/sessions/' + encodeURIComponent(uuid) + '/export');
        if (r.ok) {
          const blob = await r.blob();
          const a = document.createElement('a');
          a.href = URL.createObjectURL(blob);
          a.download = 'session-' + uuid + '.json';
          a.click();
          URL.revokeObjectURL(a.href);
        } else {
          this.sessionMsg = 'Export failed: ' + r.status;
        }
      } catch (e) {
        this.sessionMsg = 'Export failed: ' + e.message;
      }
    },
    // ---- 消息删除（manage 模式：勾选单条/多条）----
    toggleManage() {
      this.manageMode = !this.manageMode;
      this.delSel = [];
    },
    toggleMessage(m) {
      if (!this.manageMode) return;
      const i = this.delSel.indexOf(m.id);
      if (i >= 0) this.delSel.splice(i, 1);
      else this.delSel.push(m.id);
    },
    async deleteSelected() {
      const uuid = this.selectedSession;
      const ids = [...this.delSel];
      if (!ids.length || !uuid) return;
      if (!confirm('Delete ' + ids.length + ' message(s) permanently? It only cleans the stored history; the live context and token budget are NOT affected.')) return;
      try {
        const r = await this.apiFetch('/api/sessions/' + encodeURIComponent(uuid) + '/messages', {
          method: 'DELETE',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ ids }),
        });
        if (r.ok) {
          this.manageMode = false;
          this.delSel = [];
          this.sessionMsg = 'Deleted ' + ids.length + ' message(s).';
          await this.openSession(uuid);
        } else {
          this.sessionMsg = 'Delete messages failed: ' + r.status;
        }
      } catch (e) {
        this.sessionMsg = 'Delete messages failed: ' + e.message;
      }
    },
    fmtTime(iso) {
      if (!iso) return '';
      const d = new Date(iso);
      if (isNaN(d.getTime())) return iso;
      return d.toLocaleString();
    },
    async verifyToken() {
      this.authing = true;
      this.authError = '';
      try {
        const r = await fetch('/api/status?token=' + encodeURIComponent(this.token));
        if (r.ok) {
          this.authed = true;
          localStorage.setItem('llaia_token', this.token);
          this.connectWs();
        } else if (r.status === 401) {
          this.authed = false;
          this.authError = 'Incorrect token, please re-enter';
        } else {
          this.authed = false;
          this.authError = 'Service error: ' + r.status;
        }
      } catch (e) {
        this.authed = false;
        this.authError = 'Cannot connect to server: ' + e.message;
      }
      this.authing = false;
    },
    saveToken() {
      this.verifyToken();
    },

    // 回退到登录页：清除内存/本地 token、断开 WS
    forceLogin(reason) {
      if (!this.authed) return; // 已在未登录态，避免重复触发
      this.authed = false;
      this.token = '';
      localStorage.removeItem('llaia_token');
      this.authError = reason || 'Session expired, please re-enter token';
      if (this.ws) { this.ws.onclose = null; this.ws.close(); this.ws = null; }
      if (this._pingTimer) { clearInterval(this._pingTimer); this._pingTimer = null; }
    },
    // 统一的带 token 请求封装：任意 401 视为 token 与 config 不符，回退登录
    async apiFetch(baseUrl, options = {}) {
      const sep = baseUrl.includes('?') ? '&' : '?';
      const url = baseUrl + sep + 'token=' + encodeURIComponent(this.token);
      const r = await fetch(url, options);
      if (r.status === 401) {
        this.forceLogin('Token no longer matches config — please re-enter');
      }
      return r;
    },

    // ---- WS ----
    connectWs() {
      if (this.ws) { this.ws.onclose = null; this.ws.close(); }
      const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
      this.ws = new WebSocket(`${proto}//${location.host}/ws?token=${encodeURIComponent(this.token)}`);
      this.ws.onopen = () => { this.flushOutbox(); this.checkBuildFreshness(); };
      this.ws.onmessage = (e) => this.onWsMessage(JSON.parse(e.data));
      this.ws.onclose = () => {
        // 连接一断就没有事件回流，本地 busy 必须落下：否则 Send 停在 Steer 态、
        // Stop 又对着死 socket 抛异常，整个界面看起来毫无反应（服务端重启即此场景）。
        // 所有实例的 turn 都因此失联，per-instance busy 一并清空。
        if (this.busy || Object.keys(this.perBusy).some(k => this.perBusy[k])) {
          this.busy = false;
          this.perBusy = {};
          this.messages.push({ role: 'tool', text: '[disconnected] live stream lost, reconnecting…' });
          this.scrollBottom();
        }
        if (this.authed) setTimeout(() => this.connectWs(), 3000);
      };
      // 心跳保活：每 25 秒发 ping，防止浏览器/代理关闭空闲 WS
      if (this._pingTimer) clearInterval(this._pingTimer);
      this._pingTimer = setInterval(() => {
        if (this.ws && this.ws.readyState === WebSocket.OPEN) {
          this.ws.send(JSON.stringify({ type: 'ping' }));
        }
      }, 25000);
    },
    // 版本漂移自检：serve 冷启动（cargo run / 重开进程）后，老页面只经 WS 重连
    // 续命、仍跑旧 JS——界面看着活着，新功能（如审批卡片改进）全部静默失效
    // （2026-10-16 实测：页面多日未重载，审批卡片永远不出现，只能 /ok+steer）。
    // 判据：WS 连上时取 /api/status 的进程启动时刻，与**本页**首次连上的基线比较，
    // 页面存活期内变号即提示刷新；进程内 /api/restart 不变号，不误报。
    // 基线必须放内存（不能像旧实现那样存 localStorage）：serve 启动会用 --open
    // 打开新页面，新页面的 JS 本来就来自新进程，跨页面比对只会每次启动都误报
    // "Server was rebuilt"（2026-12-02 反馈修复）。
    async checkBuildFreshness() {
      try {
        const r = await fetch('/api/status?token=' + encodeURIComponent(this.token));
        if (!r.ok) return;
        const s = await r.json();
        const started = Number(s.started_at);
        if (!Number.isFinite(started)) return;
        if (this.serverStartedAt === undefined) {
          this.serverStartedAt = started;
          // 清理旧实现留下的跨页面基线，避免日后被误读
          try { localStorage.removeItem('llaia_started_at'); } catch (e) { /* 隐私模式 */ }
        } else if (this.serverStartedAt !== started) {
          this.buildStale = true;
        }
      } catch (e) { /* 服务不可达时静默，WS onclose 已有断线提示 */ }
    },

    onWsMessage(ev) {
      // 实例路由封装（ADR-0032 T7）：任务实例的 turn 事件包在 type:"instance" 里，
      // main 不封装（向后兼容）。派发期间 routingInstance 指向目标桶，
      // this.messages（getter）即目标桶——所有 handler 零改动落对桶。
      if (ev.type === 'instance') {
        this.routingInstance = ev.instance;
        try {
          this.dispatchWs(ev.event);
        } finally {
          this.routingInstance = null;
        }
        return;
      }
      this.dispatchWs(ev);
    },
    dispatchWs(ev) {
      const inst = this.routingInstance || 'main';
      switch (ev.type) {
        case 'auth_ok':
          this.flushOutbox();
          // 重连后补一次审批/问题卡片状态（断线期间注册/解析的 pending 不会重放）
          if (this.chatLoaded) { this.loadApprovals(); this.loadQuestions(); }
          // busy 回填：turn 可能在断线期间结束、done 已丢失——不回填的话恢复的
          // 队列会永远等一个不会来的 done（规格 §3.2）
          this.loadInstances();
          break;
        case 'auth_failed':
          this.forceLogin('WebSocket authentication failed, check token');
          break;
        case 'chunk':
          // streaming 守卫：回放/切线恢复的历史 assistant 消息（streaming=false）不能被新 chunk 并入
          if (this.messages.length === 0 || this.messages[this.messages.length-1].role !== 'assistant' || !this.messages[this.messages.length-1].streaming) {
            this.messages.push({ role: 'assistant', text: ev.delta, streaming: true });
          } else {
            this.messages[this.messages.length-1].text += ev.delta;
          }
          this.scrollBottom();
          break;
        case 'reasoning': {
          // 思考流：合并进当前 assistant 消息的 reasoning 字段，折叠块展示。
          // 流式期间该块自动展开（open===null 表示未手动点过），done 后收起。
          if (this.messages.length === 0 || this.messages[this.messages.length-1].role !== 'assistant' || !this.messages[this.messages.length-1].streaming) {
            this.messages.push({ role: 'assistant', text: '', reasoning: ev.delta, streaming: true });
          } else {
            const last = this.messages[this.messages.length-1];
            last.reasoning = (last.reasoning || '') + ev.delta;
          }
          this.scrollBottom();
          break;
        }
        case 'tool_start':
          // text 存工具名（不带省略号），渲染层按 output 是否到达决定形态
          this.messages.push({ role: 'tool', text: ev.name, output: null });
          break;
        case 'tool_result':
          // 合并回最近的 tool_start 消息（输出未到时先挂起），折叠展示
          if (this.messages.length && this.messages[this.messages.length-1].role === 'tool' && this.messages[this.messages.length-1].output === null) {
            this.messages[this.messages.length-1].output = ev.output;
          } else {
            this.messages.push({ role: 'tool', text: 'tool', output: ev.output });
          }
          break;
        case 'media':
          this.messages.push({ role: 'media', path: ev.path, kind: ev.kind });
          break;
        case 'approval': {
          // 审批卡片（P7）：聊天流内渲染待审批操作 + 批准/拒绝按钮。
          // 同一 id 只渲染一次（重连/刷新恢复时可能重复收到）。
          if (!this.messages.some(m => m.role === 'approval' && m.id === ev.id)) {
            this.messages.push({
              role: 'approval',
              id: ev.id,
              tool_name: ev.tool_name,
              summary: ev.summary,
              within_workspace: ev.within_workspace,
              grant_label: ev.grant_label || null,
              instance: inst,
              state: 'pending',
            });
          }
          this.scrollBottom();
          break;
        }
        case 'question': {
          // 问题卡片（ADR-0022）：聊天流内渲染待回答问题 + 选项按钮/自定义输入。
          // 同一 id 只渲染一次（重连/刷新恢复时可能重复收到）。
          if (!this.messages.some(m => m.role === 'question' && m.id === ev.id)) {
            this.messages.push({
              role: 'question',
              id: ev.id,
              question: ev.question,
              choices: ev.choices || [],
              instance: inst,
              state: 'pending',
              custom: '',
            });
          }
          this.scrollBottom();
          break;
        }
        case 'done':
        case 'error':
        case 'interrupted':
          // 终态落目标实例的 busy；busy 是当前面板的投影，后台实例结束不惊动当前面板
          this.perBusy[inst] = false;
          if (inst === this.activeInstance) this.busy = false;
          // 消息队列（规格 §1）：done=自动发送、interrupted=取回输入框、error=原样停住
          this.resolveQueueOnDone(inst, ev.type);
          // 流式结束：所有 assistant 消息退出流式态（思考块从自动展开切回折叠）
          this.messages.forEach(m => { if (m.role === 'assistant') m.streaming = false; });
          if (ev.type === 'error') this.messages.push({ role: 'tool', text: `[error: ${ev.message}]` });
          if (ev.type === 'interrupted') this.messages.push({ role: 'tool', text: '[Interrupted]' });
          // 回合结束立即刷实例 rail：turn 里可能新建/唤醒了实例（/session 等路径）
          this.loadInstances();
          break;
        case 'busy': {
          // 帧被后端拒绝且不会产生 done（消息被丢弃）：必须落 busy，否则永久卡死
          // 在 busy 态——审批/问题按钮 :disabled="busy" 全灰、手敲 /ok 被 send()
          // 拦进队列（实测：队列 auto-send 撞上 done→Busy 竞态后界面假死）。
          // alert 保留：真实 turn 在跑（多标签页等残余场景）时用户仍需知道帧被拒。
          this.perBusy[inst] = false;
          if (inst === this.activeInstance) this.syncBusy();
          if (inst === this.activeInstance) alert(ev.reason);
          break;
        }
        case 'side':
          // /btw 侧问答案、/steer 回执：独立样式消息块，不参与 turn 事件流
          this.messages.push({ role: 'side', text: ev.text });
          this.scrollBottom();
          break;
        case 'proactive':
          // cron 任务结果等主动推送：插入 chat 流便于用户查看
          this.messages.push({ role: 'tool', text: `[cron] ${ev.message}` });
          this.scrollBottom();
          break;
        case 'pong': break;
      }
    },
    wsOpen() { return !!(this.ws && this.ws.readyState === WebSocket.OPEN); },
    // 统一的文件 URL：/file 的作用域含 agent 家目录，uploads/ 产物恒可取回
    fileUrl(p) { return '/file?path=' + encodeURIComponent(p) + '&token=' + encodeURIComponent(this.token); },
    // ---- 消息队列动作（入队/steer/丢弃/取回/自动发送）----
    // localStorage 镜像：perQueue 每次变更落盘，刷新后启动恢复。
    // 不监听 storage 事件——多标签页后写覆盖先写，不做互斥（规格 §3.3）。
    persistQueue() {
      try { localStorage.setItem('llaia.msgQueue', JSON.stringify(this.perQueue)); } catch (e) { /* 配额满/隐私模式：降级为仅内存 */ }
    },
    restoreQueue() {
      try {
        const raw = localStorage.getItem('llaia.msgQueue');
        if (raw) this.perQueue = JSON.parse(raw) || {};
      } catch (e) { this.perQueue = {}; }
    },
    setQueue(inst, item) {
      if (item) this.perQueue[inst] = item; else delete this.perQueue[inst];
      this.persistQueue();
    },
    // turn 进行中 Send：文本+图整体入队（清空输入框与芯片区），显示在输入框上方
    enqueueCurrent() {
      this.setQueue(this.activeInstance, {
        text: this.inputText.trim(),
        images: this.uploaded.map(u => u.path),
        ts: Date.now(),
      });
      this.inputText = '';
      this.uploaded = [];
      this.scrollBottom();
    },
    // 取回：队列项整体回输入框（图回芯片区）。已有草稿时换行合并，不丢字。
    dequeueToDraft(inst) {
      const item = this.perQueue[inst];
      if (!item) return;
      this.setQueue(inst, null);
      this.inputText = this.inputText ? this.inputText + '\n' + item.text : item.text;
      // 图仅在目标恰为当前面板时才进芯片区（芯片区无分桶，跨面板塞会串台）
      if (inst === this.activeInstance && item.images && item.images.length) {
        for (const p of item.images) this.uploaded.push({ path: p });
      }
      this.scrollBottom();
    },
    // Steer 按钮：插话进当前 turn（复用 busy 发送通路），队列即刻腾空。
    // 断线时走 outbox 补发；不回显对话流——回执由后端 Side 消息呈现。
    steerQueue() {
      const inst = this.activeInstance;
      const item = this.perQueue[inst];
      if (!item || !item.text.trim() || (item.images && item.images.length)) return;
      const payload = item.text.toLowerCase().startsWith('/steer') ? item.text : '/steer ' + item.text;
      const frame = { type: 'chat', text: payload, instance: inst };
      this.setQueue(inst, null);
      if (this.wsOpen()) this.ws.send(JSON.stringify(frame));
      else this.queueFrame(frame, null);
    },
    // done 归因分发——事件类型即归因（web.rs 三终态：done/interrupted/error）：
    //   done        → 干净结束，队列项当普通消息自动发出（带图，与面板无关）
    //   interrupted → 用户 Stop，队列取回输入框（仅当前面板；后台实例留队列，切面板补查）
    //   error       → 解释性出错，队列原样停着等用户处理
    resolveQueueOnDone(inst, evType) {
      const item = this.perQueue[inst];
      if (!item) return;
      if (evType === 'interrupted') {
        if (inst === this.activeInstance) this.dequeueToDraft(inst);
        return;
      }
      if (evType === 'done') this.sendQueued(inst, item);
    },
    sendQueued(inst, item) {
      this.setQueue(inst, null);
      const imgs = item.images || [];
      const frame = { type: 'chat', text: item.text, images: imgs, instance: inst };
      const bubble = { role: 'user', text: item.text, images: imgs };
      if (this.wsOpen()) {
        this.ws.send(JSON.stringify(frame));
        // 自动发送立新 turn：以目标实例为准落 busy（面板可能不是它）
        this.perBusy[inst] = true;
        if (inst === this.activeInstance) this.syncBusy();
        // 气泡直接进目标实例的桶（不经 messages getter，免与派发路由串桶）
        (this.buckets[inst] || (this.buckets[inst] = [])).push(bubble);
      } else {
        // queueFrame 的 bubble 落当前面板桶：跨面板时不传，气泡只进目标桶
        this.queueFrame(frame, inst === this.activeInstance ? bubble : null);
      }
    },
    // outbox，连上后按序补发。原实现只是回一句「没连上」，等于把竞态转嫁给用户——
    // 实测用户第一次 Send 被拒、原样再按一次才发出去。
    queueFrame(frame, bubble) {
      this.outbox.push(frame);
      if (bubble) this.messages.push(bubble);
      this.messages.push({
        role: 'tool',
        text: `[queued] waiting for the WebSocket to connect (${this.outbox.length} frame(s))…`,
      });
      // 帧带 instance（缺省 main）：补发成功即该实例 turn 在跑
      this.perBusy[frame.instance || 'main'] = true;
      this.syncBusy();
      this.scrollBottom();
      if (this.authed) this.connectWs();
    },
    flushOutbox() {
      let sentChat = false;
      while (this.outbox.length && this.wsOpen()) {
        const f = this.outbox.shift();
        this.ws.send(JSON.stringify(f));
        if (f.type === 'chat' || f.type === 'approval') {
          sentChat = true;
          this.perBusy[f.instance || 'main'] = true;
        }
      }
      // 排队帧落地即等于 turn 已在跑：期间 onclose 可能把 busy 落下过，这里补回来，
      // 否则按钮停在 Send 态、Stop 又禁用，用户没法中断自己刚补发的消息。
      // busy 是当前面板的投影——补发的帧可能属于别的实例面板。
      if (sentChat) this.syncBusy();
    },
    send() {
      const text = this.inputText.trim();
      if (!text && this.uploaded.length === 0) return;
      const inst = this.activeInstance; // 帧发到当前面板的实例（ADR-0032 T7）
      const lc = text.toLowerCase();
      if (this.busy && lc === '/stop') {
        this.inputText = '';
        this.messages.push({ role: 'user', text });
        this.stop();
        return;
      }
      // 队列占用：按钮已置灰，这里兜底拦 Enter 直呼——无操作（规格 §1 矩阵：只能改队列项）
      if (this.perQueue[inst]) return;
      // turn 进行中：Send 即入队（规格 §1）——消息显示在输入框上方的队列条，
      // 等 turn 干净结束（done）自动作为普通消息发出；要立即插话用队列条上的 Steer。
      if (this.busy) {
        this.enqueueCurrent();
        return;
      }
      const imgs = this.uploaded.map(u => u.path);
      const frame = { type: 'chat', text: this.inputText, images: imgs, instance: inst };
      // images 一并挂到本地消息上：否则对话流里看不见自己发了什么图
      const bubble = { role: 'user', text: this.inputText, images: imgs };
      this.inputText = '';
      // 图片已随帧进入 outbox 或已发出，且在气泡里以缩略图常驻，芯片使命完成
      this.uploaded = [];
      if (this.wsOpen()) {
        this.ws.send(JSON.stringify(frame));
        this.messages.push(bubble);
        this.perBusy[inst] = true;
        this.busy = true;
      } else {
        this.queueFrame(frame, bubble);
      }
      this.scrollBottom(true);
    },
    stop() {
      const frame = { type: 'stop', instance: this.activeInstance };
      if (this.wsOpen()) { this.ws.send(JSON.stringify(frame)); return; }
      this.queueFrame(frame, { role: 'tool', text: '[queued] stop' });
    },
    removeUpload(i) { this.uploaded.splice(i, 1); },
    async onUpload(e) {
      const files = Array.from(e.target.files);
      // 清空 value 才能连着两次选同一张图还触发 change（+ 号是可反复点的入口）
      e.target.value = '';
      for (const f of files) {
        const fd = new FormData();
        fd.append('file', f);
        const r = await this.apiFetch('/upload', { method: 'POST', body: fd });
        if (!this.authed) return;
        if (r.ok) { const j = await r.json(); this.uploaded.push(j); }
        else { alert('Upload failed: ' + await r.text()); }
      }
    },
    renderMd(text) {
      try {
        const html = marked.parse(text || '');
        if (window.hljs) {
          // 后处理：对渲染出的代码块做语法高亮（不依赖 marked 版本 API）
          const doc = new DOMParser().parseFromString(html, 'text/html');
          doc.querySelectorAll('pre code').forEach(block => {
            try { window.hljs.highlightElement(block); } catch (_) {}
          });
          return doc.body.innerHTML;
        }
        return html;
      } catch { return text; }
    },
    scrollBottom(force) {
      // 后台实例的事件正在派发：滚的是当前可见面板，别被后台桶的节奏带走
      if (this.routingInstance && this.routingInstance !== this.activeInstance) return;
      this.$nextTick(() => {
        const el = this.$refs.messages;
        if (!el) return;
        // sticky bottom：用户上翻阅读时不抢滚动条，仅贴近底部（≤80px）或显式强制才跟随。
        // 否则流式 chunk 与 5s 审批对账轮询都会把视口拽回底部，无法回看历史。
        if (!force && el.scrollHeight - el.scrollTop - el.clientHeight > 80) return;
        el.scrollTop = el.scrollHeight;
      });
    },

    // 左栏拖拽调宽：钳制 140–420px，松手持久化到 localStorage（init 恢复）
    startRailResize(e) {
      e.preventDefault();
      const rail = this.$refs.rail;
      if (!rail) return;
      const MIN = 140, MAX = 420;
      const startX = e.clientX;
      const startW = rail.getBoundingClientRect().width;
      const move = (ev) => {
        const w = Math.min(MAX, Math.max(MIN, startW + (ev.clientX - startX)));
        rail.style.flex = `0 0 ${w}px`;
        rail.style.width = `${w}px`;
      };
      const up = () => {
        window.removeEventListener('mousemove', move);
        window.removeEventListener('mouseup', up);
        document.body.classList.remove('rail-resizing');
        try { localStorage.setItem('llaia_rail_width', String(rail.getBoundingClientRect().width)); } catch (_) {}
      };
      // 拖拽期间禁止文本选中，光标全程保持 col-resize
      document.body.classList.add('rail-resizing');
      window.addEventListener('mousemove', move);
      window.addEventListener('mouseup', up);
    },

    // ---- config ----
    async switchConfig(skipRawGuard) {
      if (!skipRawGuard && !this.confirmLeaveRawActive()) return;
      this.tab = 'config';
      const r = await this.apiFetch('/api/config');
      if (!this.authed) return;
      console.log('GET /api/config', r.status, r.ok);
      if (r.ok) {
        const data = await r.json();
        console.log('config loaded:', Object.keys(data), 'provider keys:', Object.keys(data.provider || {}));
        // P8 model catalog：data.model 是顶层目录（id → ModelEntry），无 flatten。
        // 归一化 serde skip 掉的缺省键，否则 checkbox/select 显示漂移
        //（enabled=true 省略、kind=chat 省略、capabilities=[] 省略）。
        const models = data.model || {};
        for (const id in models) {
          const m = models[id];
          if (m.enabled === undefined) m.enabled = true;
          if (!m.kind) m.kind = 'chat';
          if (!Array.isArray(m.capabilities)) m.capabilities = [];
          // thinking 未设置字段省略 → null（select 显示 unset）。
          // 注意 default = "unknown" 反序列化成 None（GET 不带该键）——语义本就是未指定。
          if (m.thinking) {
            const t = m.thinking;
            if (t.default === undefined) t.default = null;
            if (t.level_wire === undefined) t.level_wire = null;
            if (t.off_wire === undefined) t.off_wire = null;
            if (t.preserve === undefined) t.preserve = null;
          }
          // thinking 面板初始开合：已配置（任一字段非 null）默认展开，未配置默认收起
          this.thinkingOpen[id] = this.thinkingConfigured(m);
        }
        data.model = models;
        for (const pid in data.provider) {
          this.compatOpen[pid] = false;
          // platform：search 类型必显；llm family / 旧配置省略 → 空串让 select 显示占位
          if (data.provider[pid].platform === undefined) data.provider[pid].platform = '';
        }
        // proxy：缺省键 = none（强制直连，默认语义），让 select 初始显示正确
        if (data.runtime && data.runtime.proxy === undefined) data.runtime.proxy = 'none';
        this.cfg = data;
        // 初始化每个 agent 的 fallback 草稿（下拉选择暂存）
        this.fallbackDraft = {};
        for (const alias in this.cfg.agent) this.fallbackDraft[alias] = '';
        console.log('cfg after transform:', JSON.stringify(this.cfg).slice(0, 200));
      } else {
        console.error('Failed to load config:', r.status, await r.text());
      }
      const rr = await this.apiFetch('/api/config/raw');
      if (!this.authed) return;
      if (rr.ok) { this.rawToml = await rr.text(); this.$nextTick(() => this.initEditor()); }
    },
    // ---- outbound proxy ([runtime].proxy) ----
    // select 三态映射：none/system 直存，custom 才暴露 URL 输入框
    runtimeProxyMode() {
      const v = this.cfg.runtime && this.cfg.runtime.proxy;
      return (!v || v === 'none') ? 'none' : (v === 'system' ? 'system' : 'custom');
    },
    runtimeProxySet(mode) {
      if (mode === 'custom') {
        const cur = this.cfg.runtime.proxy;
        if (!cur || cur === 'none' || cur === 'system') this.cfg.runtime.proxy = '';
      } else {
        this.cfg.runtime.proxy = mode;
      }
    },
    initEditor() {
      // x-if destroys the editor DOM on section switch; drop stale detached instances
      if (cmCache.config && !cmCache.config.getWrapperElement().isConnected) cmCache.config = null;
      if (cmCache.config) { cmCache.config.setValue(this.rawToml); this.markRawClean('config'); return; }
      if (this.$refs.rawEditor && window.CodeMirror) {
        cmCache.config = CodeMirror.fromTextArea(this.$refs.rawEditor, { mode: 'toml', theme: 'material-darker', lineNumbers: true });
        cmCache.config.setValue(this.rawToml);
        this.markRawClean('config');
      }
    },
    // plain sections of the config sidebar (inline x-model-free navigation)
    switchConfigSection(name) {
      if (name === this.configSection) return;
      if (!this.confirmLeaveRawActive()) return;
      this.configSection = name;
    },
    // ---- raw editor unsaved-changes guard ----
    // x-if discards the editor DOM on navigation and re-entry reloads overwrite
    // in-editor edits, so track a change generation per raw editor and ask
    // before switching away with unsaved changes.
    markRawClean(key) {
      const ed = cmCache[key];
      if (ed) cmCache.gens[key] = ed.changeGeneration(true);
    },
    confirmLeaveRaw(key) {
      const ed = cmCache[key];
      const gen = cmCache.gens[key];
      if (!ed || !ed.getWrapperElement().isConnected || gen === undefined || ed.isClean(gen)) return true;
      return confirm('There are unsaved changes in this raw editor.\nLeaving now will discard them. Leave anyway?');
    },
    confirmLeaveRawActive() {
      if (this.tab !== 'config') return true;
      if (this.configSection === 'raw') return this.confirmLeaveRaw('config');
      if (this.configSection === 'cron' && this.cronSection === 'raw') return this.confirmLeaveRaw('cron');
      if (this.configSection === 'mcp' && this.mcpSection === 'raw') return this.confirmLeaveRaw('mcp');
      return true;
    },
    switchRaw() {
      if (!this.confirmLeaveRawActive()) return;
      this.configSection = 'raw';
      // 等待 x-if 渲染出 textarea 后再初始化编辑器
      this.$nextTick(() => this.initEditor());
    },
    async saveConfig() {
      if (!confirm('Structured save preserves comments on unchanged sections and applies provider/agent deletions.\nUse the "Raw TOML" editor for full manual control.\n\nContinue?')) return;
      // strip NaN (empty input[type=number] yields NaN, JSON.stringify turns it to null, backend u32 parse fails)
      const cfgToSend = JSON.parse(JSON.stringify(this.cfg, (key, value) => {
        // permission: empty/unset → drop so backend stores None (effective default)
        if (key === 'permission' && (value === '' || value === null || value === undefined)) return undefined;
        return typeof value === 'number' && isNaN(value) ? undefined : value;
      }));
      // 全 null 的 compat 覆盖层等价于未设置，丢弃以免在 TOML 写入空 compat = {}；
      // platform 空串归位为未设置（serde Option 会把 "" 收成 Some("")，写出脏行）
      for (const pid in cfgToSend.provider || {}) {
        const p = cfgToSend.provider[pid];
        if (p.compat && Object.values(p.compat).every(v => v === null)) {
          delete p.compat;
        }
        if (p.platform === '') delete p.platform;
      }
      // models 子树清理：全 null thinking 等价于未设置（空对象会写出空段）；kind 空串归位 chat（serde enum 拒收 ""）。
      for (const id in cfgToSend.model || {}) {
        const m = cfgToSend.model[id];
        const t = m.thinking;
        if (t) {
          for (const k of ['default', 'level_wire', 'off_wire', 'preserve']) {
            if (t[k] === '' || t[k] === undefined) delete t[k];
          }
          if (Object.keys(t).length === 0) delete m.thinking;
        }
        if (!m.kind) m.kind = 'chat';
        if (m.size === '') delete m.size;
      }
      console.log('PUT /api/config body:', JSON.stringify(cfgToSend).slice(0, 300));
      const r = await this.apiFetch('/api/config', { method: 'PUT', headers: {'Content-Type':'application/json'}, body: JSON.stringify(cfgToSend) });
      if (!this.authed) return;
      let j;
      try { j = await r.json(); } catch { j = {}; }
      console.log('PUT /api/config response:', r.status, j);
      if (r.ok) { alert('Saved ✓\n\n' + (j.note || 'Configuration applied (hot-reloaded).')); this.switchConfig(true); } else { alert('Save failed: ' + (j.error||r.status)); }
    },
    // ---- provider/agent CRUD ----
    addProvider() {
      const id = prompt('Enter new provider id (e.g., ollama, openai):');
      if (!id || !id.trim()) return;
      if (this.cfg.provider[id]) { alert('Provider already exists: ' + id); return; }
      // P8：ProviderConfig 有 deny_unknown_fields，这里不能再塞 model:{}（旧结构残留）
      this.cfg.provider[id] = { type: 'openai_compatible', base_url: '', api_key: '' };
      this.compatOpen[id] = false;
    },
    deleteProvider(pid) {
      if (!confirm('Delete provider ' + pid + '? All agents referencing it will break.')) return;
      delete this.cfg.provider[pid];
    },
    // ---- provider compat (provider-level, NOT a model) ----
    toggleCompat(pid) {
      this.compatOpen[pid] = !this.compatOpen[pid];
    },
    enableCompat(pid) {
      // 创建覆盖层对象：所有字段留 null = 继承探测结果（等价于不覆盖）
      this.cfg.provider[pid].compat = {
        supports_developer_role: null,
        reasoning_to_content: null,
        max_tokens_field: null,
        streaming_usage: null,
        infer_finish_reason: null,
        requires_assistant_after_tool: null,
        disable_thinking_template: null,
        native_tool_calling: null,
      };
    },
    disableCompat(pid) {
      // 回到 null = 完全不覆盖，纯按 base_url 探测
      this.cfg.provider[pid].compat = null;
    },
    // ---- provider family 辅助（P8）----
    effectiveType(pid) {
      const p = (this.cfg.provider || {})[pid];
      return p ? (p.type || 'openai_compatible') : '';
    },
    isServiceProvider(pid) {
      // 后端 load 期已把旧 type=tavily/baidu/brave 归一化为 search + platform，
      // 前端只见统一的 search 类型
      return this.effectiveType(pid) === 'search';
    },
    // llm family：可承载 [model.<id>] 条目的 provider（添加模型的下拉只列这些）
    llmProviders() {
      const out = [];
      for (const pid in this.cfg.provider || {}) {
        if (!this.isServiceProvider(pid)) out.push(pid);
      }
      return out.sort();
    },
    // service family：纯凭据搜索/抽取服务（tools.search.provider 下拉只列这些）
    serviceProviders() {
      const out = [];
      for (const pid in this.cfg.provider || {}) {
        if (this.isServiceProvider(pid)) out.push(pid);
      }
      return out.sort();
    },

    // ---- Models 选项卡（P8）：目录 CRUD + 添加流 ----
    // 名字过滤：大小写不敏感子串命中（命中 = 输入串是卡片名的一部分）
    nameFilterHit(text, filter) {
      return !filter.trim() || String(text || '').toLowerCase().includes(filter.trim().toLowerCase());
    },
    // 过滤后的模型 id 列表（过滤条：名字 / provider / kind / multimodal）
    filteredModels() {
      const f = this.modelFilter;
      const out = [];
      for (const id in this.cfg.model || {}) {
        const m = this.cfg.model[id];
        if (!this.nameFilterHit(id, this.modelNameFilter) && !this.nameFilterHit(m.model, this.modelNameFilter)) continue;
        if (f.provider && m.provider !== f.provider) continue;
        if (f.kind && (m.kind || 'chat') !== f.kind) continue;
        if (f.multimodal && !(m.capabilities || []).includes('multimodal')) continue;
        out.push(id);
      }
      return out.sort();
    },
    updateModelColCount() {
      this.modelColCount = Math.min(3, Math.max(1, Math.floor(window.innerWidth / 420))) || 1;
    },
    // 卡片标题两行拆分：P8 起 id 是一元标识、可含任意点号（如 qwen3.8-flash-coder），
    // 不能按 '.' 切分——首行固定用 entry 的 provider 字段，尾段用完整 id。
    modelTitleParts(id) {
      const p = (this.cfg.model[id] && this.cfg.model[id].provider) || '';
      return p ? { head: p + '.', tail: id } : { head: '', tail: id };
    },
    // 通用固定分列：按列表顺序依次填入"当前条数最少"的列。
    // 刻意不用"最矮列优先"——那会让分列结果依赖卡片实际渲染高度，任何卡片
    // 展开/折叠都会把后面的卡片甩到别的列（正是要修的跳动问题）。
    // 按条数分配只看索引：分列在列表变化时才重算，列内高度变化互不影响。
    dealColumns(list) {
      const cols = Array.from({ length: this.modelColCount }, () => []);
      const sizes = cols.map(() => 0);
      for (const id of list) {
        const i = sizes.indexOf(Math.min(...sizes));
        cols[i].push(id);
        sizes[i]++;
      }
      return cols;
    },
    modelColumns() {
      return this.dealColumns(this.filteredModels());
    },
    // Provider 选项卡与 Models 共用同一套瀑布流（列数/resize 也共用 modelColCount）
    filteredProviderIds() {
      const out = [];
      for (const pid of Object.keys(this.cfg.provider || {}).sort()) {
        if (this.nameFilterHit(pid, this.providerNameFilter)) out.push(pid);
      }
      return out;
    },
    providerColumns() {
      return this.dealColumns(this.filteredProviderIds());
    },
    openAddModel() {
      this.addModelDraft = { provider: '', id: '', model: '', kind: 'chat', size: '', multimodal: false, context_size: '', max_tokens: '' };
      this.addModelOpen = true;
    },
    confirmAddModel() {
      const d = this.addModelDraft;
      const pid = d.provider;
      if (!pid || !this.cfg.provider[pid]) { alert('Select a provider first.'); return; }
      if (this.isServiceProvider(pid)) { alert('Search/service providers cannot host models.'); return; }
      let id = (d.id || '').trim();
      if (!id) { alert('Enter a model id.'); return; }
      const serverModel = (d.model || '').trim();
      if (!serverModel) { alert('Enter the server-side model name.'); return; }
      // id 冲突：probe 拾取会把 id 自动填成 server model 名，第二个 provider 挂同一模型时
      // 必然撞名。同 provider 同模型 = 重复添加，拦住；跨 provider = 建议 provider 限定 id，
      // 否则目录里两条同名模型只能靠 `@provider` 后缀区分，选错就是走错端点/凭据。
      if (this.cfg.model[id]) {
        const own = this.cfg.model[id];
        if (own.provider === pid && own.model === serverModel) {
          alert('Model already added: ' + id + ' (' + pid + ' · ' + serverModel + ').');
          return;
        }
        const sugg = this.suggestModelId(pid, serverModel);
        const ok = confirm(
          'Model id "' + id + '" is taken by ' + own.provider + ' · ' + own.model + '.\n\n' +
          'Add this one as "' + sugg + '" instead? (both stay visible as `id @provider`)'
        );
        if (!ok) return;
        id = sugg;
        d.id = sugg;
      }
      const kind = d.kind || 'chat';
      // anthropic/gemini 仅 chat（Config::load 同样校验，这里提前拦截给出行内提示）
      if (this.effectiveType(pid) !== 'openai_compatible' && kind !== 'chat') {
        alert('Provider type ' + this.effectiveType(pid) + ' only supports kind=chat.'); return;
      }
      const entry = { provider: pid, model: serverModel, kind, enabled: true,
                      context_size: null, max_tokens: null,
                      capabilities: d.multimodal ? ['multimodal'] : [] };
      // 可选参数：留空 = null（保持"探针探测 / 兜底基线"行为），填了才覆盖
      const ctx = parseInt(d.context_size, 10);
      const mt = parseInt(d.max_tokens, 10);
      if (Number.isFinite(ctx)) entry.context_size = ctx;
      if (Number.isFinite(mt)) entry.max_tokens = mt;
      if (kind === 'image' && (d.size || '').trim()) entry.size = d.size.trim();
      this.cfg.model[id] = entry;
      this.thinkingOpen[id] = false;
      this.addModelOpen = false;
    },
    // capabilities 里的 multimodal 位翻转（checkbox 绑定数组不便，走方法）
    toggleMultimodal(id) {
      const m = this.cfg.model[id];
      if (!m) return;
      if (!Array.isArray(m.capabilities)) m.capabilities = [];
      const i = m.capabilities.indexOf('multimodal');
      if (i >= 0) m.capabilities.splice(i, 1); else m.capabilities.push('multimodal');
    },
    // ---- 模型级 thinking 能力声明（P2-12，P8 改按目录 id 寻址）----
    toggleThinking(id) {
      const m = this.cfg.model[id];
      if (!m) return;
      // 首次展开且尚无配置段时补一个全 null 存根（保存时全空段被丢弃，等价于不写 [thinking]）。
      // 开合本身只翻 thinkingOpen，不碰配置——已配置的模型折叠后配置原样保留。
      if (!m.thinking && !this.thinkingOpen[id]) {
        m.thinking = { default: null, level_wire: null, off_wire: null, preserve: null };
      }
      this.thinkingOpen[id] = !this.thinkingOpen[id];
    },
    thinkingConfigured(m) {
      return m.thinking && Object.values(m.thinking).some(v => v !== null);
    },
    deleteModel(id) {
      if (!confirm('Delete model ' + id + '? Agents/tools referencing it will break.')) return;
      delete this.cfg.model[id];
      delete this.thinkingOpen[id];
      delete this.probeStatus[id];
      delete this.probeModelBusy[id];
    },

    // ---- 模型探测（P5 W2，P8 后仅服务 Models 选项卡的添加流） ----
    // 注意：方法名不能与 data 属性 probeModels（探测结果 map）同名——
    // 方法体内 this.probeModels = {...} 会把方法自身覆盖成普通对象，首次探测后按钮全部失灵。
    async runProbe(pid) {
      const p = this.cfg.provider[pid];
      this.probing = pid;
      this.probeMsg = { ...this.probeMsg, [pid]: '' };
      try {
        const r = await this.apiFetch('/api/providers/' + encodeURIComponent(pid) + '/models', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ base_url: p.base_url, api_key: p.api_key })
        });
        const j = await r.json();
        if (j.ok) {
          this.probeModels = { ...this.probeModels, [pid]: j.models || [] };
          this.probeMsg = { ...this.probeMsg, [pid]: this.probeModels[pid].length
            ? this.probeModels[pid].length + ' model(s) found'
            : 'Endpoint reachable but no models returned.' };
        } else {
          this.probeModels = { ...this.probeModels, [pid]: [] };
          this.probeMsg = { ...this.probeMsg, [pid]: 'Probe failed: ' + (j.error || r.status) };
        }
      } catch (e) {
        this.probeModels = { ...this.probeModels, [pid]: [] };
        this.probeMsg = { ...this.probeMsg, [pid]: 'Probe failed: ' + e.message };
      } finally {
        this.probing = null;
      }
    },

    // ---- 单模型可用性探测（Models 选项卡每个模型卡的 Probe 按钮） ----
    // 用「编辑器当前值」探测：后端按 provider 端点 + model 名发一次最小 chat 请求，
    // 能返回即代表该模型真实可用（不只是 GET /models 列表可见）。key 掩码 '••••' 由后端回退真值。
    // P8：路径段用模型目录 id（后端只用 body.model，路径段仅日志语义）。
    async probeModel(id) {
      if (this.probeModelBusy[id]) return;
      const m = (this.cfg.model || {})[id];
      if (!m || !m.model) { this.probeStatus[id] = 'error: empty model id'; return; }
      const p = (this.cfg.provider || {})[m.provider];
      if (!p) { this.probeStatus[id] = 'error: provider not found: ' + m.provider; return; }
      this.probeModelBusy = { ...this.probeModelBusy, [id]: true };
      this.probeStatus = { ...this.probeStatus, [id]: '' };
      try {
        const r = await this.apiFetch(
          '/api/providers/' + encodeURIComponent(m.provider) +
          '/models/' + encodeURIComponent(id) + '/probe',
          {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ base_url: p.base_url, api_key: p.api_key, model: m.model })
          }
        );
        const j = await r.json();
        const v = j.ok
          ? 'ok'
          : 'error: ' + (j.error || ('HTTP ' + r.status));
        this.probeStatus = { ...this.probeStatus, [id]: v };
      } catch (e) {
        this.probeStatus = { ...this.probeStatus, [id]: 'error: ' + e.message };
      } finally {
        this.probeModelBusy = { ...this.probeModelBusy, [id]: false };
      }
    },
    probeModelBtnText(id) {
      const v = this.probeStatus[id];
      if (this.probeModelBusy[id]) return 'Probing…';
      if (v === 'ok') return '✓ ok';
      if (v) return '✗';
      return 'Probe';
    },
    probeModelBtnTitle(id) {
      const v = this.probeStatus[id] || '';
      return v && v !== 'ok' ? v : 'Probe this model';
    },
    // 必须返回布尔 true/false：Alpine 对表达式含 '.' 且值为 undefined 时会转成 ''，
    // 而 '' 不在其 [null,undefined,false] 移除列表里，会把 disabled 设置上。
    //（见 vendor/alpine.min.js 的 bind 处理器 dot 规则）。用 helper 规避。
    probeBusy(id) {
      return !!this.probeModelBusy[id];
    },

    addAgent() {
      const alias = prompt('Enter new agent alias (e.g., coder, translator):');
      if (!alias || !alias.trim()) return;
      if (this.cfg.agent[alias]) { alert('Agent already exists: ' + alias); return; }
      this.cfg.agent[alias] = {
        model: '',
        denied_tools: [], delegate_timeout: 120, fallback: [],
      };
      this.fallbackDraft[alias] = '';
    },
    // agent model/fallback 的可选项：models 目录里 kind=chat 且 enabled 的 id（P8 一元 ref）。
    // enabled = false 的模型不列出（只管可发现性；显式当前值由下拉的 "(current)" 兜底）。
    modelRefs() {
      return this.kindModelRefs('chat');
    },
    // 模型显示名（紧凑）：`id @provider`。
    // 目录允许不同 provider 挂同名 server model（openai/gpt-4o vs openrouter/openai/gpt-4o），
    // 裸 id 在两个下拉里长得一样、来源不同，选错只能靠猜——provider 必须显式可见。
    modelLabel(ref) {
      const m = (this.cfg.model || {})[ref];
      return m && m.provider ? ref + ' @' + m.provider : ref;
    },
    // hover 全量信息：provider · server model（与 id 相同则省略）· 非 chat 的 kind
    modelFullLabel(ref) {
      const m = (this.cfg.model || {})[ref];
      if (!m) return ref;
      let s = ref + ' — ' + m.provider;
      if (m.model && m.model !== ref) s += ' · ' + m.model;
      const kind = m.kind || 'chat';
      if (kind !== 'chat') s += ' · ' + kind;
      return s;
    },
    // 目录 id 冲突时建议的 provider 限定名：`<provider>-<server model>`，非标识符字符压成 '-'
    // （server model 常带 '/' 和 ':'，如 openai/gpt-4o、qwen3:32b）
    suggestModelId(pid, serverModel) {
      const base = (pid + '-' + (serverModel || 'model')).replace(/[^A-Za-z0-9._-]+/g, '-');
      let id = base;
      let n = 2;
      while (this.cfg.model && this.cfg.model[id]) id = base + '-' + n++;
      return id;
    },
    // 按 kind 过滤目录（tts/image_gen 卡片的 model 下拉数据源）
    kindModelRefs(kind) {
      const refs = [];
      for (const id in this.cfg.model || {}) {
        const m = this.cfg.model[id];
        if (m.enabled === false) continue;
        if ((m.kind || 'chat') !== kind) continue;
        refs.push(id);
      }
      return refs.sort();
    },
    ttsModelRefs() { return this.kindModelRefs('tts'); },
    imageModelRefs() { return this.kindModelRefs('image'); },
    // 该 provider 下是否已有 server model 相同的目录条目（probe 拾取下拉标灰防重复添加）
    probeModelAdded(pid, serverModel) {
      for (const id in this.cfg.model) {
        const m = this.cfg.model[id];
        if (m.provider === pid && m.model === serverModel) return true;
      }
      return false;
    },
    addFallback(alias) {
      const ref = this.fallbackDraft[alias];
      if (!ref) return;
      const ag = this.cfg.agent[alias];
      if (!ag) return;
      if (!Array.isArray(ag.fallback)) ag.fallback = [];
      // 逻辑层兜底（下拉已禁用主模型与既有条目，这里防 draft 残值等旁路）
      if (ref !== ag.model && !ag.fallback.includes(ref)) ag.fallback.push(ref);
      this.fallbackDraft[alias] = '';
    },
    removeFallback(alias, i) {
      const ag = this.cfg.agent[alias];
      if (!ag || !Array.isArray(ag.fallback)) return;
      ag.fallback.splice(i, 1);
    },
    deleteAgent(alias) {
      if (alias === 'main') { alert('Cannot delete main agent'); return; }
      if (!confirm('Delete agent ' + alias + '?')) return;
      delete this.cfg.agent[alias];
    },
    async validateRaw() {
      const toml = cmCache.config ? cmCache.config.getValue() : this.rawToml;
      const r = await this.apiFetch('/api/config/validate', { method: 'POST', headers: {'Content-Type':'application/json'}, body: JSON.stringify({ toml }) });
      if (!this.authed) return;
      const j = await r.json();
      this.rawMsg = j.ok ? '✓ Valid' : '✗ ' + j.error;
    },
    async saveRaw() {
      const toml = cmCache.config ? cmCache.config.getValue() : this.rawToml;
      const r = await this.apiFetch('/api/config/raw', { method: 'PUT', headers: {'Content-Type':'application/json'}, body: JSON.stringify({ toml }) });
      if (!this.authed) return;
      let j;
      try { j = await r.json(); } catch { j = {}; }
      if (r.ok) { this.markRawClean('config'); alert('Saved ✓\n\n' + (j.note || 'Configuration applied (hot-reloaded).')); this.switchConfig(); }
      else { alert('Save failed: ' + (j.error || r.status) + (j.line ? '\nPosition (char offset): ' + j.line : '')); }
    },

    // ---- cron ----
    async switchCron() {
      if (!this.confirmLeaveRawActive()) return;
      this.tab = 'config';
      this.configSection = 'cron';
      if (this.cronSection === 'tasks') await this.loadCron();
      else if (this.cronSection === 'history') await this.loadCronHistory();
      else if (this.cronSection === 'raw') { await this.loadCronRaw(); this.$nextTick(() => this.initCronEditor()); }
    },
    async switchCronSection(name) {
      if (!this.confirmLeaveRawActive()) return;
      this.cronSection = name;
      if (name === 'tasks') await this.loadCron();
      else if (name === 'history') await this.loadCronHistory();
      else if (name === 'raw') { await this.loadCronRaw(); this.$nextTick(() => this.initCronEditor()); }
    },
    async loadCron() {
      this.cronMsg = '';
      const r = await this.apiFetch('/api/cron');
      if (!this.authed) return;
      if (r.ok) { this.cronTasks = await r.json(); }
      else if (r.status === 503) { this.cronTasks = []; this.cronMsg = 'Cron scheduler not running'; }
      else { this.cronMsg = 'Load failed: ' + r.status; }
    },
    async loadCronHistory() {
      const r = await this.apiFetch('/api/cron/history');
      if (!this.authed) return;
      if (r.ok) { this.cronHistory = await r.json(); }
    },
    async loadCronRaw() {
      const r = await this.apiFetch('/api/cron/raw');
      if (!this.authed) return;
      if (r.ok) { const j = await r.json(); this.cronRaw = j.raw || ''; this.cronRawMsg = ''; }
    },
    initCronEditor() {
      // x-if destroys the editor DOM on section switch; drop stale detached instances
      if (cmCache.cron && !cmCache.cron.getWrapperElement().isConnected) cmCache.cron = null;
      if (cmCache.cron) { cmCache.cron.setValue(this.cronRaw); this.markRawClean('cron'); return; }
      if (this.$refs.cronRawEditor && window.CodeMirror) {
        cmCache.cron = CodeMirror.fromTextArea(this.$refs.cronRawEditor, { mode: 'toml', theme: 'material-darker', lineNumbers: true });
        cmCache.cron.setValue(this.cronRaw);
        this.markRawClean('cron');
      }
    },
    async saveCronRaw() {
      const toml = cmCache.cron ? cmCache.cron.getValue() : this.cronRaw;
      const r = await this.apiFetch('/api/cron/raw', { method: 'PUT', headers: {'Content-Type':'application/json'}, body: JSON.stringify({ raw: toml }) });
      if (!this.authed) return;
      let j;
      try { j = await r.json(); } catch { j = {}; }
      if (r.ok) { this.cronRawMsg = '✓ ' + (j.note || 'Saved (hot-reloaded).'); this.markRawClean('cron'); }
      else { this.cronRawMsg = '✗ ' + (j.error || r.status) + (j.line ? ' (char: ' + j.line + ')' : ''); }
    },
    async triggerCron(id) {
      this.cronMsg = `Triggering ${id}...`;
      const r = await this.apiFetch(`/api/cron/${encodeURIComponent(id)}/trigger`, { method: 'POST' });
      if (!this.authed) return;
      if (r.ok) { this.cronMsg = `✓ Task ${id} triggered`; }
      else { let j; try { j = await r.json(); } catch { j = {}; } this.cronMsg = '✗ Trigger failed: ' + (j.error || r.status); }
    },

    // ---- mcp ----
    async switchMcp() {
      if (!this.confirmLeaveRawActive()) return;
      this.tab = 'config';
      this.configSection = 'mcp';
      if (this.mcpSection === 'servers') await this.loadMcp();
      else if (this.mcpSection === 'raw') { await this.loadMcpRaw(); this.$nextTick(() => this.initMcpEditor()); }
    },
    async switchMcpSection(name) {
      if (!this.confirmLeaveRawActive()) return;
      this.mcpSection = name;
      if (name === 'servers') await this.loadMcp();
      else if (name === 'raw') { await this.loadMcpRaw(); this.$nextTick(() => this.initMcpEditor()); }
    },
    async loadMcp() {
      this.mcpMsg = '';
      const r = await this.apiFetch('/api/mcp');
      if (!this.authed) return;
      if (r.ok) { const j = await r.json(); this.mcpServers = j.servers || []; }
      else { this.mcpMsg = 'Load failed: ' + r.status; }
    },
    async saveMcp() {
      const patches = this.mcpServers.map(s => ({ id: s.id, enabled: !!s.enabled }));
      const r = await this.apiFetch('/api/mcp', {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ servers: patches }),
      });
      if (!this.authed) return;
      let j; try { j = await r.json(); } catch { j = {}; }
      if (r.ok && j.ok) {
        this.mcpMsg = '✓ ' + (j.note || 'Saved (hot-reloaded).');
        await this.loadMcp();
      } else {
        this.mcpMsg = '✗ ' + (j.error || j.note || r.status);
      }
    },
    async loadMcpRaw() {
      const r = await this.apiFetch('/api/mcp/raw');
      if (!this.authed) return;
      if (r.ok) { const j = await r.json(); this.mcpRaw = j.raw || ''; this.mcpRawMsg = ''; }
    },
    initMcpEditor() {
      // x-if destroys the editor DOM on section switch; drop stale detached instances
      if (cmCache.mcp && !cmCache.mcp.getWrapperElement().isConnected) cmCache.mcp = null;
      if (cmCache.mcp) { cmCache.mcp.setValue(this.mcpRaw); this.markRawClean('mcp'); return; }
      if (this.$refs.mcpRawEditor && window.CodeMirror) {
        cmCache.mcp = CodeMirror.fromTextArea(this.$refs.mcpRawEditor, { mode: 'toml', theme: 'material-darker', lineNumbers: true });
        cmCache.mcp.setValue(this.mcpRaw);
        this.markRawClean('mcp');
      }
    },
    async saveMcpRaw() {
      const toml = cmCache.mcp ? cmCache.mcp.getValue() : this.mcpRaw;
      const r = await this.apiFetch('/api/mcp/raw', { method: 'PUT', headers: {'Content-Type':'application/json'}, body: JSON.stringify({ raw: toml }) });
      if (!this.authed) return;
      let j;
      try { j = await r.json(); } catch { j = {}; }
      if (r.ok) { this.mcpRawMsg = '✓ ' + (j.note || 'Saved (hot-reloaded).'); this.markRawClean('mcp'); }
      else { this.mcpRawMsg = '✗ ' + (j.error || r.status); }
    },
    async testMcp(id) {
      this.mcpTesting = id;
      this.mcpMsg = `Testing ${id}...`;
      try {
        const r = await this.apiFetch(`/api/mcp/${encodeURIComponent(id)}/test`, { method: 'POST' });
        if (!this.authed) return;
        let j;
        try { j = await r.json(); } catch { j = {}; }
        if (r.ok && j.ok) {
          this.mcpMsg = `✓ ${id} connected, ${(j.tools || []).length} tools`;
          await this.loadMcp();
        } else {
          this.mcpMsg = `✗ ${id}: ${j.error || r.status}`;
        }
      } finally {
        this.mcpTesting = null;
      }
    },

    // ---- skills ----
    async switchSkills() {
      if (!this.confirmLeaveRawActive()) return;
      this.configSection = 'skills';
      this.tab = 'config';
      await this.loadSkills();
    },
    async loadSkills() {
      this.skillMsg = '';
      const r = await this.apiFetch('/api/skills');
      if (!this.authed) return;
      if (r.ok) { const j = await r.json(); this.skills = j.skills || []; }
      else { this.skillMsg = 'Load failed: ' + r.status; }
    },
    async toggleSkill(name, active) {
      const r = await this.apiFetch(`/api/skills/${encodeURIComponent(name)}/active`, { method: 'PUT', headers: {'Content-Type':'application/json'}, body: JSON.stringify({ active }) });
      if (!this.authed) return;
      if (r.ok) { this.skillMsg = `✓ ${name} ${active ? 'enabled' : 'disabled'} (takes effect after saving the config or restarting)`; }
      else { let j; try { j = await r.json(); } catch { j = {}; } this.skillMsg = '✗ ' + (j.error || r.status); await this.loadSkills(); }
    },
    async editSkill(name) {
      const r = await this.apiFetch(`/api/skills/${encodeURIComponent(name)}/content`);
      if (!this.authed) return;
      if (r.ok) {
        const j = await r.json();
        this.skillEditing = name;
        this.skillContent = j.content || '';
        this.skillContentMsg = '';
      } else { this.skillMsg = 'Load SKILL.md failed: ' + r.status; }
    },
    async saveSkillContent() {
      const name = this.skillEditing;
      if (!name) return;
      const r = await this.apiFetch(`/api/skills/${encodeURIComponent(name)}/content`, { method: 'PUT', headers: {'Content-Type':'application/json'}, body: JSON.stringify({ content: this.skillContent }) });
      if (!this.authed) return;
      let j;
      try { j = await r.json(); } catch { j = {}; }
      if (r.ok) { this.skillContentMsg = '✓ Saved (takes effect after saving the config or restarting)'; }
      else { this.skillContentMsg = '✗ ' + (j.error || r.status); }
    },
    async newSkill() {
      const name = prompt('Enter new skill name (letters / digits / - _ .):');
      if (!name || !name.trim()) return;
      const r = await this.apiFetch('/api/skills', { method: 'POST', headers: {'Content-Type':'application/json'}, body: JSON.stringify({ name: name.trim() }) });
      if (!this.authed) return;
      let j;
      try { j = await r.json(); } catch { j = {}; }
      if (r.ok) { this.skillMsg = '✓ Created ' + name.trim(); await this.loadSkills(); }
      else { alert('Create failed: ' + (j.error || r.status)); }
    },
    async deleteSkill(name) {
      if (!confirm('Delete skill ' + name + '? The whole skill directory will be removed.')) return;
      const r = await this.apiFetch(`/api/skills/${encodeURIComponent(name)}`, { method: 'DELETE' });
      if (!this.authed) return;
      if (r.ok) { this.skillMsg = '✓ Deleted ' + name; await this.loadSkills(); }
      else { let j; try { j = await r.json(); } catch { j = {}; } this.skillMsg = '✗ ' + (j.error || r.status); }
    },

    // ---- uploads（H5 手动清理） ----
    async switchUploads() {
      if (!this.confirmLeaveRawActive()) return;
      this.configSection = 'uploads';
      this.tab = 'config';
      await this.loadUploads();
    },
    async loadUploads() {
      this.uploadsMsg = '';
      const r = await this.apiFetch('/api/uploads');
      if (!this.authed) return;
      if (r.ok) {
        const j = await r.json();
        this.uploads = j.files || [];
        this.uploadsTotal = j.total_bytes || 0;
        this.uploadsDir = j.dir || '';
      } else { this.uploadsMsg = 'Load failed: ' + r.status; }
    },
    async deleteUpload(name) {
      if (!confirm('Delete ' + name + '? Chat history referencing it will lose the file.')) return;
      const r = await this.apiFetch(`/api/uploads/${encodeURIComponent(name)}`, { method: 'DELETE' });
      if (!this.authed) return;
      let j;
      try { j = await r.json(); } catch { j = {}; }
      if (r.ok) { this.uploadsMsg = '✓ Deleted ' + name; await this.loadUploads(); }
      else { this.uploadsMsg = '✗ ' + (j.error || r.status); }
    },

    // ---- doctor（P6） ----
    async switchDoctor() {
      if (!this.confirmLeaveRawActive()) return;
      this.tab = 'config';
      this.configSection = 'doctor';
    },
    async runDoctor() {
      this.doctorRunning = true;
      try {
        const r = await this.apiFetch('/api/doctor');
        if (r.ok) {
          const j = await r.json();
          this.doctorChecks = j.checks || [];
        } else {
          this.doctorChecks = [{ name: 'doctor', status: 'error', detail: 'HTTP ' + r.status }];
        }
      } catch (e) {
        this.doctorChecks = [{ name: 'doctor', status: 'error', detail: e.message }];
      }
      this.doctorRunning = false;
    },

    // ---- about ----
    async switchAbout() {
      if (!this.confirmLeaveRawActive()) return;
      this.tab = 'config';
      this.configSection = 'about';
      const r = await this.apiFetch('/api/status');
      if (!this.authed) return;
      if (r.ok) { this.status = await r.json(); }
    },
    // reload serve in place: the backend tears down and rebuilds all subsystems
    // (channels/tools/MCP) from the current config.toml without exiting the
    // process; poll /api/status until the listener is back, then reload the page
    async restartService() {
      if (!confirm('Reload llaia with the current config? Channels, tools and MCP will be rebuilt (same process).')) return;
      this.restarting = true;
      this.restartMsg = 'Reloading…';
      try {
        const r = await this.apiFetch('/api/restart', { method: 'POST' });
        if (!r.ok) {
          this.restartMsg = 'Reload failed: HTTP ' + r.status;
          this.restarting = false;
          return;
        }
      } catch (e) {
        // listener may be rebound before the response landed; keep polling
      }
      this.restartMsg = 'Waiting for service to come back…';
      const t0 = Date.now();
      const poll = async () => {
        if (Date.now() - t0 > 30000) {
          this.restartMsg = 'Service did not come back in 30s; check the terminal.';
          this.restarting = false;
          return;
        }
        try {
          const r = await fetch('/api/status?token=' + encodeURIComponent(this.token));
          if (r.ok) { location.reload(); return; }
        } catch (e) { /* still down, retry */ }
        setTimeout(poll, 1500);
      };
      // in-process reload is fast: first probe after 1s
      setTimeout(poll, 1000);
    },
    // stop serve process via /api/shutdown; serve_cmd then runs the shared
    // cleanup (cron stop + channel task abort) and exits (ADR-0018)
    async shutdownService() {
      if (!confirm('Stop the llaia serve process now? This will terminate all channels and exit.')) return;
      this.shuttingDown = true;
      this.shutdownMsg = 'Stopping…';
      try {
        const r = await this.apiFetch('/api/shutdown', { method: 'POST' });
        if (!this.authed) return;
        if (r.ok) {
          this.shutdownMsg = 'Service stopped. You may close this page.';
        } else {
          this.shutdownMsg = 'Shutdown failed: HTTP ' + r.status;
          this.shuttingDown = false;
        }
      } catch (e) {
        this.shutdownMsg = 'Request failed: ' + e.message;
        this.shuttingDown = false;
      }
    },
    // check for a newer release via GitHub Releases latest API
    async checkUpdate() {
      this.checkingUpdate = true;
      this.updateCheckInfo = null;
      try {
        const r = await this.apiFetch('/api/update/check', { method: 'GET' });
        if (!this.authed) return;
        if (r.ok) {
          this.updateCheckInfo = await r.json();
        } else {
          this.updateCheckInfo = { error: 'Update check failed: HTTP ' + r.status, current: this.status ? this.status.version : '' };
        }
      } catch (e) {
        this.updateCheckInfo = { error: 'Update check failed: ' + e.message };
      } finally {
        this.checkingUpdate = false;
      }
    },
    formatBytes(n) { if (n < 1024) return n + ' B'; if (n < 1048576) return (n/1024).toFixed(1)+' KB'; return (n/1048576).toFixed(1)+' MB'; },
    // ---- Stats (plan.md W3) ----
    switchStats() {
      if (!this.confirmLeaveRawActive()) return;
      this.tab = 'stats';
      if (!this.stats) this.loadStats();
    },
    async loadStats() {
      // turn 中 /api/stats/tokens 抢不到 agent 锁，请求会一直挂着：短路不发，提示用户稍后再试
      if (this.busy) {
        this.statsLoading = false;
        this.statsError = 'Agent turn in progress — try again after it finishes.';
        return;
      }
      this.statsLoading = true;
      this.statsError = '';
      // GitHub 风格 54 列贡献网格：53 个整周 + 当前周（周日起至今天），每格一天
      const days = 53 * 7 + new Date().getDay() + 1;
      this.stats = null;
      try {
        const r = await this.apiFetch('/api/stats/tokens?days=' + days, { method: 'GET' });
        if (!this.authed) return;
        if (r.ok) {
          this.stats = await r.json();
          // 网格亮度分档的最大值（prompt+completion 合计）
          this.stats._max = Math.max(1, ...this.stats.series.map(d => d.prompt_tokens + d.completion_tokens));
          this.stats._grid = this.buildStatsGrid(this.stats.series);
          this.stats._months = this.buildStatsMonthLabels(this.stats._grid);
          // grid 下方汇总卡：最近 7 天（series 尾部 7 个补零 bucket）
          const w = this.stats.series.slice(-7);
          const p = w.reduce((s, d) => s + d.prompt_tokens, 0);
          const c = w.reduce((s, d) => s + d.completion_tokens, 0);
          const n = w.reduce((s, d) => s + d.requests, 0);
          this.stats._week = { prompt: p, completion: c, tokens: p + c, requests: n };
        } else {
          this.statsError = 'Failed to load stats: HTTP ' + r.status;
        }
      } catch (e) {
        this.statsError = 'Failed to load stats: ' + e.message;
      } finally {
        this.statsLoading = false;
      }
    },
    // 把逐天 series 排成 54 列 × 7 行（行=周日..周六，列=周）；首日应为周日（服务端按本地日补零）
    buildStatsGrid(series) {
      if (!series.length) return [];
      const cells = series.map(d => d);
      while (cells.length % 7 !== 0) cells.push(null);
      const weeks = [];
      for (let i = 0; i < cells.length; i += 7) weeks.push(cells.slice(i, i + 7));
      return weeks;
    },
    // 每列顶部的月份标签：该列首个有效日的月份与前列不同时标注
    buildStatsMonthLabels(weeks) {
      const names = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
      return weeks.map((w, i) => {
        const cell = w.find(x => x);
        if (!cell || i === 0) return '';
        const prev = weeks[i - 1].find(x => x);
        return prev && prev.date.slice(5, 7) !== cell.date.slice(5, 7) ? names[+cell.date.slice(5, 7) - 1] : '';
      });
    },
    // 对数分档（token 用量重尾，线性分档会让多数格子同色）：0=无用量，1..4 按亮度递增
    gridLevel(v) {
      if (!v) return 0;
      const t = Math.log(v + 1) / Math.log((this.stats._max || 1) + 1);
      return 1 + Math.min(3, Math.floor(t * 4));
    },
    gridCellTitle(cell) {
      if (!cell) return '';
      return cell.date + ': ' + this.fmtTokens(cell.prompt_tokens) + ' in / ' + this.fmtTokens(cell.completion_tokens) + ' out (' + cell.requests + ' req)';
    },
    fmtTokens(n) {
      if (n == null) return '0';
      if (n < 1000) return String(n);
      return (n/1000).toFixed(1) + 'k';
    },
  };
}
