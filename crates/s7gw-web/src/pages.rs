//! 内置页面（欢迎 / 配置 / 实时 / 历史），纯服务端拼 HTML + 原生 JS，不引入前端构建链。
//!
//! 设计取舍：
//! - **四个页面共用一个端口**，用路径区分（`/`、`/config`、`/realtime`、`/history`），
//!   前缀由 `config.ini` 的 `webApi路由` 决定。现场只开一个端口、一条防火墙例外，
//!   页面之间跳转也不用跨端口。
//! - 所有页面只在运行时注入一个 `BASE` 常量（`""` 或 `"/gw"`），其余静态资源内联，
//!   断网也能用（工控机常常没有外网）。
//! - 实时页用 WebSocket 推，不再每秒一次 HTTP 轮询：PLC 数量多时轮询会把网关本身的
//!   采集线程拖慢，WebSocket 一帧只占几十 KB。

/// 公共样式（现代一点的浅色/深色自适应，不依赖任何 CDN）
const CSS: &str = r##"
*{box-sizing:border-box}
:root{
  --bg:#f2f4f7;--card:#fff;--fg:#1f2329;--mut:#6b7280;--line:#e5e6eb;
  --acc:#1664ff;--acc2:#e8f0ff;--ok:#00b42a;--warn:#ff7d00;--err:#f53f3f;--shadow:0 1px 3px rgba(0,0,0,.06)
}
@media (prefers-color-scheme:dark){
  :root{--bg:#141417;--card:#1d1d21;--fg:#e6e8eb;--mut:#9aa0a6;--line:#2c2c31;
        --acc:#4d8bff;--acc2:#1b2740;--shadow:0 1px 3px rgba(0,0,0,.5)}
}
html,body{margin:0;background:var(--bg);color:var(--fg);
  font:14px/1.6 -apple-system,"Segoe UI","Microsoft YaHei",system-ui,sans-serif}
a{color:var(--acc);text-decoration:none}
header{position:sticky;top:0;z-index:20;display:flex;align-items:center;gap:18px;
  padding:12px 22px;background:var(--card);border-bottom:1px solid var(--line);box-shadow:var(--shadow)}
.brand{font-weight:700;font-size:16px;letter-spacing:.3px}
.brand small{font-weight:400;color:var(--mut);margin-left:6px;font-size:12px}
nav{display:flex;gap:4px;flex:1}
nav a{padding:6px 12px;border-radius:8px;color:var(--mut);font-weight:500}
nav a:hover{background:var(--acc2);color:var(--acc)}
nav a.on{background:var(--acc2);color:var(--acc)}
.pill{font-size:12px;padding:3px 10px;border-radius:99px;background:var(--acc2);color:var(--acc)}
main{max-width:1240px;margin:0 auto;padding:22px}
.card{background:var(--card);border:1px solid var(--line);border-radius:14px;
  box-shadow:var(--shadow);padding:18px 20px;margin-bottom:16px}
.card h2{margin:0 0 4px;font-size:15px}
.card .desc{margin:0 0 14px;color:var(--mut);font-size:12.5px}
.grid{display:grid;grid-template-columns:repeat(auto-fill,minmax(280px,1fr));gap:12px 18px}
/* ---- 参数卡片里的一个字段（v0.8.0）----
   以前「标题 / 输入框 / 备注」三层全是同一种灰，上下又贴得紧，看不出
   哪个标签属于哪个框。现在分三层：标题深色加粗 + 左侧蓝色竖标；
   输入框居中；备注浅灰小字、单独缩进。字段之间给足间距。 */
.fld{margin:0 0 18px}
.fld:last-child{margin-bottom:0}
.grid>.fld,.fgrid>.fld{margin:0}          /* 网格里由 gap 负责间距，避免叠加 */
.fld>label.f{display:block;color:var(--fg);font-weight:600;font-size:12.5px;
  letter-spacing:.2px;margin:0 0 6px;padding-left:10px;position:relative}
.fld>label.f::before{content:"";position:absolute;left:0;top:3px;width:3px;height:12px;
  border-radius:2px;background:var(--acc);opacity:.85}
.fld>.hint{color:var(--mut);font-size:11.5px;line-height:1.55;margin:6px 0 0;padding-left:10px}
/* 通用参数用的网格：行距比 .grid 大一倍，让上下两个字段明显分开 */
.fgrid{display:grid;grid-template-columns:repeat(auto-fill,minmax(300px,1fr));gap:20px 24px;margin-top:14px}
label.f{display:block;font-size:12.5px;color:var(--mut);margin-bottom:4px}
/* v0.9.2：密码框也要走这套样式——以前漏了 type=password，
   「登录账户」卡片里的三个密码框跟上面的"当前账户"长得不一样（边框/内边距都不同） */
input[type=text],input[type=password],input[type=number],input[type=datetime-local],select{
  width:100%;padding:7px 10px;border:1px solid var(--line);border-radius:8px;
  background:var(--bg);color:var(--fg);font:inherit;font-size:13px;outline:none}
input:focus,select:focus{border-color:var(--acc);box-shadow:0 0 0 3px var(--acc2)}
.hint{font-size:11.5px;color:var(--mut);margin-top:3px}
.head{display:flex;align-items:center;gap:10px}
.head h2{flex:1}
.sw{position:relative;width:44px;height:24px;flex:0 0 auto}
.sw input{opacity:0;width:0;height:0}
.sw span{position:absolute;inset:0;background:#c9cdd4;border-radius:99px;transition:.2s;cursor:pointer}
.sw span:before{content:"";position:absolute;width:18px;height:18px;left:3px;top:3px;
  background:#fff;border-radius:50%;transition:.2s}
.sw input:checked + span{background:var(--ok)}
.sw input:checked + span:before{transform:translateX(20px)}
button{padding:8px 16px;border:0;border-radius:8px;background:var(--acc);color:#fff;
  font:inherit;font-size:13px;font-weight:500;cursor:pointer}
button:hover{filter:brightness(1.08)}
button.ghost{background:transparent;border:1px solid var(--line);color:var(--fg)}
button:disabled{opacity:.5;cursor:not-allowed}
.bar{display:flex;align-items:center;gap:10px;flex-wrap:wrap;margin-bottom:12px}
.bar .grow{flex:1}
table{width:100%;border-collapse:collapse;font-size:13px}
th,td{padding:7px 10px;text-align:left;border-bottom:1px solid var(--line);white-space:nowrap}
th{color:var(--mut);font-weight:500;font-size:12px;position:sticky;top:0;background:var(--card)}
tbody tr:hover{background:var(--acc2)}
.mono{font-variant-numeric:tabular-nums;font-family:ui-monospace,Consolas,monospace}
.dot{display:inline-block;width:8px;height:8px;border-radius:50%;background:var(--err);margin-right:6px}
.dot.on{background:var(--ok)}
.tag{font-size:11px;padding:1px 7px;border-radius:6px;background:var(--acc2);color:var(--acc)}
.mut{color:var(--mut)}
.err{color:var(--err)}.ok{color:var(--ok)}
.tbl-wrap{max-height:60vh;overflow:auto;border:1px solid var(--line);border-radius:10px}
.sel-list{max-height:52vh;overflow:auto;border:1px solid var(--line);border-radius:10px;padding:6px}
.sel-list label{display:flex;align-items:center;gap:7px;padding:3px 6px;border-radius:6px;font-size:13px;cursor:pointer}
.sel-list label:hover{background:var(--acc2)}
.sel-list .grp{font-size:12px;color:var(--mut);padding:8px 6px 2px;font-weight:600}
.two{display:grid;grid-template-columns:250px 1fr;gap:16px;align-items:start}
@media (max-width:820px){.two{grid-template-columns:1fr}}
/* 实时页两栏：左栏宽度可拖（--leftw），中间留一条 10px 的拖拽条 */
.two2{display:grid;grid-template-columns:var(--leftw,320px) 10px minmax(0,1fr);align-items:start}
@media (max-width:900px){.two2{grid-template-columns:1fr}.split{display:none}}
.split{cursor:col-resize;align-self:stretch;min-height:140px;border-radius:6px;
  background:linear-gradient(90deg,transparent 3px,var(--line) 3px,var(--line) 7px,transparent 7px)}
.split:hover{background:var(--acc2)}
/* 表头里的小竖条：拖动它改"点位"列宽度 */
.rs{display:inline-block;width:9px;height:13px;margin-left:8px;cursor:col-resize;
  border-left:2px solid var(--line);vertical-align:middle}
.rs:hover{border-left-color:var(--acc)}
/* 固定表格布局下过长的点位名截断显示，不再压到隔壁列 */
#rows td{overflow:hidden;text-overflow:ellipsis}
#spin{position:fixed;inset:0;background:rgba(0,0,0,.35);display:none;
  align-items:center;justify-content:center;z-index:60}
#spin.on{display:flex}
/* 进程重启遮罩：比 #spin 更"死"，不允许点掉，等网关自己起来 */
#reboot{position:fixed;inset:0;background:rgba(0,0,0,.55);display:none;
  align-items:center;justify-content:center;z-index:80}
#reboot.on{display:flex}
#reboot .rbox{display:flex;flex-direction:column;align-items:center;gap:14px;
  background:var(--card);border:1px solid var(--line);border-radius:14px;padding:26px 34px;
  box-shadow:0 10px 40px rgba(0,0,0,.35);max-width:440px;text-align:center;font-size:14px;line-height:1.6}
#reboot .spinner{border-color:rgba(128,128,128,.3);border-top-color:var(--acc)}
.spinner{width:44px;height:44px;border:4px solid rgba(255,255,255,.3);
  border-top-color:#fff;border-radius:50%;animation:sp .8s linear infinite}
@keyframes sp{to{transform:rotate(360deg)}}
/* 提示条（v0.10.4）：从右下角挪到**顶部居中**，从上往下落入，多条纵向层叠
   为什么改：右下角和浏览器的下载/扩展提示、以及历史页的分页控件抢位置；
   而且底部弹出时"最新一条"会盖住"刚才那条"，一次连点几下只能看见最后一句。 */
.toasts{position:fixed;top:16px;left:50%;transform:translateX(-50%);
  display:flex;flex-direction:column;align-items:center;gap:8px;
  z-index:90;pointer-events:none;width:max-content;max-width:min(92vw,560px)}
.toast{background:var(--card);border:1px solid var(--line);
  border-left:4px solid var(--acc);border-radius:10px;padding:10px 16px;
  box-shadow:0 8px 24px rgba(0,0,0,.22);font-size:13px;line-height:1.5;
  white-space:pre-wrap;text-align:left;max-width:100%;
  animation:toastIn .22s cubic-bezier(.2,.9,.3,1.2) both}
.toast.bad{border-left-color:var(--err)}
.toast.out{animation:toastOut .18s ease-in both}
@keyframes toastIn{from{opacity:0;transform:translateY(-14px) scale(.97)}to{opacity:1;transform:none}}
@keyframes toastOut{to{opacity:0;transform:translateY(-10px) scale(.98)}}
.chart-wrap{position:relative;width:100%}
.chart-wrap svg{width:100%;height:auto;display:block}
.legend{display:flex;flex-wrap:wrap;gap:4px 16px;font-size:12px;margin:8px 0 2px}
.legend i{display:inline-block;width:10px;height:10px;border-radius:3px;margin-right:5px}
.ctip{position:absolute;pointer-events:none;background:var(--card);border:1px solid var(--line);
  border-radius:8px;padding:6px 10px;font-size:12px;box-shadow:0 4px 16px rgba(0,0,0,.18);
  display:none;z-index:5;white-space:nowrap;color:var(--fg)}
.ctip .r{display:flex;align-items:center;gap:6px}
.ctip i{display:inline-block;width:8px;height:8px;border-radius:2px}
.pager{display:flex;align-items:center;gap:8px;flex-wrap:wrap;margin-top:12px}
.pager .grow{flex:1}
.pager input{width:78px;padding:6px 8px}
/* ================= 手机端适配（v0.12.0）=================
   桌面没问题，但现场值班常拿手机看实时值。窄屏下以前有三处明显毛病：
   ① 顶部「品牌 + 导航 + 状态胶囊」三行都放不下，横向溢出；
   ② 实时值表格是固定列宽（PLC 110 + 点位 280 + 类型 90 + 地址 120 = 600px），
      超过手机宽度后浏览器把"值"列压成 0 宽 —— 这就是"卡片被裁剪、看不到实时值"；
   ③ 历史页的图是 1000×340 的 viewBox 按 100% 宽度硬压，手机上字只有 2~3px 高。
   处理原则：手机上先保证"这台 PLC 这个点现在是多少"能看清，信息可以少，不能糊。 */
@media (max-width:760px){
  header{gap:10px;padding:10px 12px;flex-wrap:wrap}
  .brand{font-size:15px}
  .brand small{display:none}
  /* 导航自己横向滚：概览 + 参数配置 + 实时数据 + 历史数据 在 375px 宽下放不全 */
  nav{order:3;flex:1 0 100%;overflow-x:auto;padding-bottom:2px;scrollbar-width:none}
  nav::-webkit-scrollbar{display:none}
  nav a{padding:6px 10px;font-size:13px;white-space:nowrap}
  main{padding:12px}
  .card{padding:14px;border-radius:12px}
  .grid,.fgrid{grid-template-columns:1fr;gap:14px}
  .bar{gap:8px}
  /* 工具栏里的"定宽 210px"输入框在手机上会互相挤，改成占满一行 */
  .bar input[type=datetime-local],.bar select,.bar input[type=text]{width:100%}
  .bar .grow{flex:1 0 100%}
  .two2{grid-template-columns:1fr}
  /* 实时值表格：手机上只保留 PLC / 点位 / 值；类型和地址收起，
     列宽改由内容自己算（auto），不再用 280px 死宽度把"值"列挤没 */
  #rtTab{table-layout:auto}
  #rtTab col{width:auto!important}
  #rtTab th:nth-child(3),#rtTab td:nth-child(3),
  #rtTab th:nth-child(4),#rtTab td:nth-child(4){display:none}
  #rtTab td:nth-child(2){white-space:normal;word-break:break-all}
  #rtTab td,#rtTab th{padding:7px 8px}
  #rtTab td:nth-child(1){white-space:normal;font-size:12px}
  .sel-list{max-height:38vh}
  .tbl-wrap{max-height:50vh}
  /* 图表：不压缩，改成可横向滚动；SVG 保底 640px 宽，字才看得清 */
  .chart-wrap{overflow-x:auto;-webkit-overflow-scrolling:touch}
  .chart-wrap svg{min-width:640px}
  .legend{font-size:11px;gap:2px 10px}
  .pager input{width:64px}
  .toasts{top:8px;max-width:94vw}
}
"##;

/// 页面公共骨架：`nav` 高亮当前页
///
/// 注意：这里**不能**用 `format!`——模板里全是 CSS/JS 的花括号，会被当成占位符；
/// 统一用 `__XXX__` 记号做字符串替换。
fn shell(title: &str, base: &str, cur: &str, body: &str, show_remote: bool) -> String {
    // 注意：欢迎页的路径必须是 `/`，不能写空串——空串会渲染成 `href=""`，
    // 点了只是"刷新当前页"，看起来就像"进不去欢迎页"。
    //
    // `show_remote`：网关形态（`远程操作台使能 = 0`）不建操作台连接，导航里也就
    // 不该出现"远程设备"——点进去只会看到"未启用"，纯属让人误会。
    let mut items: Vec<(&str, &str)> = vec![
        ("/", "欢迎"),
        ("/config", "参数配置"),
        ("/realtime", "实时数据"),
        ("/history", "历史查询"),
    ];
    if show_remote {
        items.push(("/remote", "远程设备"));
    }
    let nav = items
        .iter()
        .map(|(p, t)| {
            let cls = if *p == cur { " class=\"on\"" } else { "" };
            format!("<a href=\"__BASE__{p}\"{cls}>{t}</a>")
        })
        .collect::<String>();

    const PAGE: &str = r##"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>__TITLE__ · s7gw</title><style>__CSS__</style>
<script>const BASE="__BASE__";
// 注意：这段公共脚本必须放在 <head>——页面自己的 <script> 在 body 里，
// 浏览器是"边解析边执行"，放到底部会让页面脚本先跑、把 spin()/jget() 当成未定义。
function toast(msg,bad){const box=document.getElementById('toasts');
  if(!box)return;
  // v0.10.4：多条并存（层叠），不再互相覆盖；最多同时 4 条，多的从最老的开始挤掉
  const t=document.createElement('div');
  t.className='toast'+(bad?' bad':'');
  t.textContent=msg;
  box.appendChild(t);
  while(box.children.length>4) box.firstElementChild.remove();
  const life=bad?6000:2500;
  setTimeout(()=>{
    t.classList.add('out');
    setTimeout(()=>t.remove(),200);
  },life);}
function spin(on){const el=document.getElementById('spin');
  // 页面脚本先于 #spin 执行，先记下想要的状态，DOM 就绪后补上
  if(el){el.className=on?'on':'';window.__spinPending=null;}else{window.__spinPending=on;}}
// 进程重启遮罩 + 起来后回登录页（v0.8.7）
// 背景：配置里改了通用参数/PLC 列表，只能重启进程；会话存在内存里，重启后必然失效，
// 所以这里盖住页面，等接口重新响应（/api/me 返回 401 说明新进程已起来、登录态已清）再跳登录页。
function rebootMask(msg){
  const d=document.getElementById('reboot');
  if(!d)return;
  const m=document.getElementById('rebootMsg');if(m&&msg)m.textContent=msg;
  d.className='on';
}
async function waitBackThenLogin(){
  // 先给老进程留出退出时间：它收到重启请求后 400ms 才退，看门狗约 3 秒拉回
  await new Promise(r=>setTimeout(r,3000));
  const t0=Date.now();
  while(Date.now()-t0<90000){
    try{
      const r=await fetch(BASE+'/api/me',{cache:'no-store'});
      if(r.status===401){location=BASE+'/login';return;}   // 新进程起来了，登录态已失效
    }catch(e){/* 进程还没起来：连接被拒绝，继续等 */}
    await new Promise(r=>setTimeout(r,1500));
  }
  const m=document.getElementById('rebootMsg');
  if(m)m.textContent='等了 90 秒网关还没起来：请确认看门狗/systemd 在运行，或手动启动 s7gw serve。';
}
async function jget(url){const r=await fetch(BASE+url,{cache:'no-store'});
  // v0.9.2：登录保持时间到期（会话在服务端是内存态，过期就 401）→ 直接回登录页，
  // 不要再把"未登录或登录已过期"当普通接口错误弹 toast，页面还留在原地能点。
  if(r.status===401){location=BASE+'/login?next='+encodeURIComponent(location.pathname.slice(BASE.length)||'/');throw new Error('登录已过期');}
  const txt=await r.text();
  try{return JSON.parse(txt);}catch(e){throw new Error('接口没有返回 JSON（HTTP '+r.status+'）：'+txt.slice(0,120));}}
// 会话看守：页面放着不动也要能自己退回登录页（只看 401，不看网络错误，
// 进程重启那几秒连不上不能把用户踢走——那种情况由 rebootMask 单独处理）
async function sessionWatch(){
  try{const r=await fetch(BASE+'/api/me',{cache:'no-store'});
    if(r.status===401)location=BASE+'/login';}catch(e){}
}
setTimeout(sessionWatch,5000);
setInterval(sessionWatch,60000);
// 顶栏在线数：四个页面共用，否则只有欢迎页/实时页会变，其它页一直挂着"连接中"
async function refreshStatus(){
  const el=document.getElementById('status');if(!el)return;
  try{
    const h=await (await fetch('/health',{cache:'no-store'})).json();
    el.textContent=h.online+'/'+h.total+' 在线';
    el.style.background = (h.total>0 && h.online===h.total) ? '' : 'rgba(255,125,0,.18)';
    el.style.color = (h.total>0 && h.online===h.total) ? '' : 'var(--warn)';
  }catch(e){ el.textContent='服务无响应'; el.style.color='var(--err)'; }
}
// 顶栏账户：显示当前登录名；还是默认密码时标红，提醒去改
async function refreshWho(){
  const el=document.getElementById('who');if(!el)return;
  try{
    const me=await (await fetch(BASE+'/api/me',{cache:'no-store'})).json();
    if(me.ok){
      el.textContent=me.user+(me.default_password?'（默认密码）':'');
      el.style.color=me.default_password?'var(--warn)':'';
      el.title=(me.default_password?'还在用默认密码 admin，点这里去改':'点这里去改密码');
    }
  }catch(e){}
}
document.addEventListener('DOMContentLoaded',()=>{
  if(window.__spinPending!=null) spin(window.__spinPending);
  refreshStatus();setInterval(refreshStatus,3000);
  refreshWho();
});
</script>
</head>
<body><header>
  <div class="brand">s7gw<small>工业协议转换网关</small></div>
  <nav>__NAV__</nav>
  <div class="pill" id="status">连接中…</div>
  <a class="pill" id="who" href="__BASE__/config#account" title="当前登录账户">账户</a>
  <a class="pill" href="__BASE__/logout" title="退出登录">退出</a>
</header>
<main>__BODY__</main>
<div id="spin"><div class="spinner"></div></div>
<!-- 进程重启遮罩（v0.8.7）：判定要重启时盖住页面，起来以后自动回登录页 -->
<div id="reboot"><div class="rbox"><div class="spinner"></div><div id="rebootMsg">网关正在重启…</div></div></div>
<div class="toasts" id="toasts"></div>
</body></html>"##;

    PAGE.replace("__TITLE__", title)
        .replace("__CSS__", CSS)
        .replace("__NAV__", &nav)
        .replace("__BODY__", body)
        .replace("__BASE__", base)
}

/// 登录页（v0.7.9）
///
/// ## 为什么是独立一页（不复用 `shell`）
///
/// `shell` 里有导航、在线数、"退出"按钮——未登录时这些全是无效信息，
/// 而且点一下就会又跳回登录页。登录页只留一个表单，一屏搞定。
///
/// `next`：登录后回到原来想去的页面（从 `gate` 里带上来的），只接受站内路径。
pub fn login(base: &str, next: &str, bad: bool, default_pw: bool) -> String {
    // 只放行站内相对路径，避免 `next=//evil.com` 这种开放重定向
    let next = if next.starts_with('/') && !next.starts_with("//") {
        next.to_string()
    } else {
        String::new()
    };
    // 只放纯文本：外层 `<div class="err" id="err">` 在模板里已经写死，
    // 这里再套一层 div 就会变成 div 套 div（`?bad=1` 首屏提示会多一层框）
    let err = if bad { "账户或密码不对" } else { "" };
    let hint = if default_pw {
        r##"<div class="hint">首次使用：账户 <b>admin</b>，密码 <b>admin</b>。登录后请到「参数配置 → 登录账户」改掉。</div>"##
    } else {
        // v0.8.0：配置文件里存的是哈希。手写明文也认——启动时会自动转成哈希
        r##"<div class="hint">忘记密码：在网关机器上打开 config.ini，把 <code>Web密码</code> 直接改成新密码（写明文即可，启动时自动转哈希），再重启程序。</div>"##
    };
    const PAGE: &str = r##"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>登录 · s7gw</title>
<style>
*{box-sizing:border-box}
:root{--bg:#f2f4f7;--card:#fff;--fg:#1f2329;--mut:#6b7280;--line:#e5e6eb;--acc:#1664ff;--acc2:#e8f0ff;--err:#f53f3f}
@media (prefers-color-scheme:dark){:root{--bg:#141417;--card:#1d1d21;--fg:#e6e8eb;--mut:#9aa0a6;--line:#2c2c31;--acc:#4d8bff;--acc2:#1b2740}}
html,body{margin:0;height:100%;background:var(--bg);color:var(--fg);
  font:14px/1.6 -apple-system,"Segoe UI","Microsoft YaHei",system-ui,sans-serif}
.wrap{min-height:100%;display:flex;align-items:center;justify-content:center;padding:24px}
.box{width:100%;max-width:360px;background:var(--card);border:1px solid var(--line);
  border-radius:16px;padding:26px 26px 22px;box-shadow:0 6px 28px rgba(0,0,0,.12)}
.brand{font-weight:700;font-size:18px;letter-spacing:.3px}
.brand small{display:block;font-weight:400;color:var(--mut);font-size:12px;margin-top:2px}
label.f{display:block;font-size:12.5px;color:var(--mut);margin:14px 0 4px}
input{width:100%;padding:9px 11px;border:1px solid var(--line);border-radius:9px;
  background:var(--bg);color:var(--fg);font:inherit;font-size:14px;outline:none}
input:focus{border-color:var(--acc);box-shadow:0 0 0 3px var(--acc2)}
button{width:100%;margin-top:18px;padding:10px;border:0;border-radius:9px;background:var(--acc);
  color:#fff;font:inherit;font-size:14px;font-weight:600;cursor:pointer}
button:hover{filter:brightness(1.08)}
button:disabled{opacity:.6;cursor:not-allowed}
.err{color:var(--err);font-size:12.5px;margin-top:10px;font-weight:600}
/* 没有报错时别留一块空白（JS 也会 display:none，这里是首屏兜底） */
.err:empty{display:none}
.hint{color:var(--mut);font-size:11.5px;margin-top:14px;line-height:1.7}
code{font-family:ui-monospace,Consolas,monospace}
</style></head><body>
<div class="wrap"><div class="box">
  <div class="brand">s7gw<small>工业协议转换网关 · 管理界面</small></div>
  <form id="f" autocomplete="on">
    <label class="f" for="u">账户</label>
    <input id="u" name="user" type="text" value="admin" autocomplete="username" autofocus>
    <label class="f" for="p">密码</label>
    <input id="p" name="password" type="password" autocomplete="current-password">
    <button id="ok" type="submit">登录</button>
  </form>
  <div class="err" id="err">__ERR__</div>
  __HINT__
</div></div>
<script>
const BASE="__BASE__", NEXT="__NEXT__";
// 错误提示位固定在卡片里（id=err）。以前是"没有就临时创建一个挂到 body 末尾"，
// 于是报错落在居中卡片的外面下方，多数窗口下根本看不见——现场就成了"输错密码没反应"。
const errBox=document.getElementById('err');
function say(msg){
  errBox.textContent=msg||'';
  errBox.style.display=msg?'':'none';
}
say(errBox.textContent);
document.getElementById('f').onsubmit=async(ev)=>{
  ev.preventDefault();
  const btn=document.getElementById('ok');
  const pw=document.getElementById('p');
  if(!pw.value){say('请输入密码');pw.focus();return;}
  btn.disabled=true;btn.textContent='登录中…';say('');
  try{
    const r=await fetch(BASE+'/api/login',{method:'POST',headers:{'Content-Type':'application/json'},
      body:JSON.stringify({user:document.getElementById('u').value.trim(),password:pw.value})});
    // 非 JSON（网关正在重启、反代 502、路由 404）也要说清楚，别只抛 "Unexpected token"
    const raw=await r.text();
    let j=null;
    try{ j=JSON.parse(raw); }catch(_){ }
    if(!j){
      throw new Error(r.ok?('登录接口返回异常：'+raw.slice(0,120))
                          :('登录失败（HTTP '+r.status+'），网关可能正在重启'));
    }
    if(!j.ok) throw new Error(j.error||'账户或密码不对');
    location=NEXT||BASE+'/';
  }catch(e){
    btn.disabled=false;btn.textContent='登录';
    // 网络层失败（fetch 直接 reject）只有一句 "Failed to fetch"，翻成人话
    say(e&&e.message&&e.message!=='Failed to fetch'
        ? e.message
        : '连不上网关：检查地址/端口，或网关是否在运行');
    pw.select();
  }
};
// 重新输入时清掉上一次的报错，免得"改完还挂着旧提示"分不清是新的还是旧的
document.getElementById('p').addEventListener('input',()=>{ if(errBox.textContent) say(''); });
</script>
</body></html>"##;
    PAGE.replace("__BASE__", base)
        .replace("__NEXT__", &next)
        .replace("__ERR__", err)
        .replace("__HINT__", hint)
}

/// 欢迎页：`http://ip:端口/` 只有这一页，告诉现场"服务活着、去哪里配置"
pub fn welcome(base: &str, remote_only: bool, console: bool) -> String {
    // 远程管理台（`s7gw remote`）：本机没有采集任务，实时/历史必然是空的，
    // 顶一条醒目说明，免得现场看到"0 台 PLC"以为网关挂了
    let banner = if remote_only {
        r##"
<div class="card" style="border-left:4px solid #f5a524">
  <h2>远程管理模式</h2>
  <p class="desc">本机只做<b>远程管理台</b>：不采集 PLC、不开 Modbus / IEC 104 / WebAPI，也不参加 MQTT 上报。<br>
  去 <a href="__BASE__/remote"><b>远程设备</b></a> 页面选择一台网关，即可远程看目录、传文件、改配置、重启它。<br>
  <span class="mut">要恢复成网关功能，用 <code>s7gw serve -c config.ini</code>（或直接双击 exe）启动。</span></p>
</div>
"##
    } else {
        ""
    };
    let body = r##"
<div class="card">
  <h2>欢迎使用 s7gw</h2>
  <p class="desc">西门子 S7 / 三菱 MC / 罗克韦尔 CIP / Modbus TCP / MQTT / IEC 104 工业协议转换网关（Rust 版）</p>
  <div id="sum" class="mut">正在读取运行状态…</div>
  <div class="bar" style="margin-top:16px">
    <a href="__BASE__/config"><button>参数配置</button></a>
    <a href="__BASE__/realtime"><button class="ghost">实时数据</button></a>
    <a href="__BASE__/history"><button class="ghost">历史查询</button></a>
  </div>
</div>
<div class="card">
  <h2>对外接口（组态 / 上位机用）</h2>
  <p class="desc">在 <b>WebAPI</b> 服务的端口上（默认 5100），可以单独关掉，不影响本页面；接口固定在根路径，不受页面路由前缀影响</p>
  <table>
    <thead><tr><th>接口</th><th>方法</th><th>说明</th></tr></thead>
    <tbody>
      <tr><td class="mono">/get</td><td>GET</td><td>全量数据 <code>{"PLC@点位": 值}</code></td></tr>
      <tr><td class="mono">/post</td><td>POST/GET</td><td>下发写入（JSON / 表单 / 查询串都认，不校验 Content-Type）</td></tr>
      <tr><td class="mono">/set</td><td>POST/GET</td><td>同 <code>/post</code></td></tr>
      <tr><td class="mono">/points</td><td>GET</td><td>点表结构（类型/地址/权限/寄存器号/IOA）</td></tr>
      <tr><td class="mono">/health</td><td>GET</td><td>在线数量、轮次、PDU</td></tr>
    </tbody>
  </table>
</div>
<script>
// 设备状态卡片**实时刷新**：以前只在进入页面时拉一次 /health，
// 现场就变成"页面开着，PLC 掉线了卡片还是绿的"，得手动刷新才更新。
// 现在每 2 秒拉一次（这个接口只读内存快照，几十台 PLC 也很轻）。
function drawSum(h){
  const ok=h.ok?'<span class="ok">全部在线</span>':'<span class="err">部分离线</span>';
  // v0.11.3：允许 0 台 PLC。这时只开了管理页面，转发全部停用，
  // 必须在这页说清楚"下一步去哪操作"，否则现场会以为网关没起来
  const empty=h.total===0;
  document.getElementById('sum').innerHTML=
    (empty?('<div class="err">当前 <b>0 台 PLC</b>：只启动了管理页面，Modbus / IEC104 / BACnet / MQTT 数据转发均未启用。<br>'+
      '请到 <a href="__BASE__/config"><b>参数配置</b></a> 点“新增一台”，填好 IP、点位表并保存，'+
      '网关会自动重启，之后开始转发。</div><br>'):'')+
    'PLC 在线 '+h.online+' / '+h.total+' 台，状态 '+ok+
    ' <span class="mut">（更新于 '+new Date().toLocaleTimeString('zh-CN',{hour12:false})+'）</span><br>'+
    h.plcs.map(p=>'<span class="dot'+(p.online?' on':'')+'"></span>'+p.plc+
      ' <span class="mut">'+(p.online?('轮次 '+p.seq+' · PDU '+p.pdu+' · 点位 '+p.ok_points+'/'+p.points):(p.note||'离线'))+'</span>')
      .join('<br>');
}
async function tick(){
  try{
    // /health 是根路径接口，不受页面路由前缀影响，所以这里直接写绝对路径
    const h=await (await fetch('/health',{cache:'no-store'})).json();
    drawSum(h);
  }catch(e){
    document.getElementById('sum').innerHTML='<span class="err">读取状态失败：'+e+'</span>';
  }
}
tick();
setInterval(tick,2000);
</script>
"##;
    // 远程管理台的说明卡片放最前面（本机没有 PLC，状态行会是 0 台，先说清楚）
    let body = format!("{banner}{body}");
    shell("欢迎", base, "/", &body, console)
}

/// 配置页：协议卡片（各带使能开关）+ 通用参数 + PLC 列表，保存即写回 config.ini
pub fn config(base: &str, console: bool) -> String {
    let body = r##"
<div class="card">
  <div class="head"><h2>转换协议</h2>
    <span class="mut" style="font-size:12px">开关/端口改完保存即<b>自动热重启</b>该服务，不用重启程序</span></div>
  <div class="grid" id="cards" style="margin-top:12px"></div>
</div>
<div class="card">
  <h2>通用参数</h2>
  <p class="desc">采集与日志行为</p>
  <div class="fgrid" id="general"></div>
</div>
<div class="card">
  <div class="head"><h2>PLC 列表</h2><button class="ghost" onclick="addPlc()">新增一台</button></div>
  <p class="desc">对应 config.ini 的 <code>控制器参数</code>。<b>关掉"启用"开关 = 在配置文件里把该行注释掉</b>（行还在，随时能开回来；原版 Python 也能正常读）。PLC 列表改动需重启 s7gw 生效。<br>
  <b>协议</b>：<code>s7</code> 西门子（机架/卡槽填 0,0 即可）；<code>cip</code> 罗克韦尔 PLC（机架=背板端口，ControlLogix 一般填 1，卡槽=CPU 槽号，直连都填 0）；<code>cip-np</code> 罗克韦尔非 PLC 设备（点表要写预置标签名或第 9 列对象寻址）；<code>mc</code> 三菱 MC（机架/卡槽=网络号/站号，直连都填 0，IP 可写 <code>192.168.1.10:5562</code> 指定端口）。<br>
  CIP 点表的「起始位置」是<b>数组下标</b>，「DB块地址」列忽略；MC 点表的「DB块地址」是<b>软元件代号</b>（D/M/X/Y/W/R…），「起始位置」是<b>软元件编号</b>（X/Y/B/W 按十六进制，可写 <code>100.3</code> 取 D100 第 3 位）。</p>
  <div class="tbl-wrap" style="max-height:none">
    <table><thead><tr>
      <th>启用</th><th>名称</th><th>IP</th><th>Modbus ID</th><th>协议</th><th>机架</th><th>槽号</th><th>点表文件</th><th></th>
    </tr></thead><tbody id="plcs"></tbody></table>
  </div>
</div>
<div class="card" id="account">
  <h2>登录账户</h2>
  <p class="desc">进入管理界面要账户+密码（默认 <b>admin / admin</b>，建议第一次登录就改掉）。改密码<b>必须输原密码</b>，
  新密码只以 <b>PBKDF2-SHA256 哈希</b>写进 config.ini 的 <code>Web密码</code>（不再是明文），并<b>立即生效</b>；
  改完所有已登录的浏览器都会被踢回登录页。</p>
  <div class="fgrid">
    <div class="fld"><label class="f">当前账户</label><input type="text" id="acctUser" readonly></div>
    <div class="fld"><label class="f">原密码</label><input type="password" id="acctOld" autocomplete="current-password" placeholder="当前正在用的密码">
      <div class="hint">就是你现在登录用的那个密码</div></div>
    <div class="fld"><label class="f">新密码</label><input type="password" id="acctNew" autocomplete="new-password" placeholder="最长 64 个字符">
      <div class="hint">建议 8 位以上，混用字母/数字/符号</div></div>
    <div class="fld"><label class="f">确认新密码</label><input type="password" id="acctNew2" autocomplete="new-password" placeholder="再输一遍">
      <div class="hint">两次输入必须一致</div></div>
    <div class="fld"><label class="f">会话有效期</label><input type="text" data-key="Web会话时长" id="acctTtl" placeholder="默认 12">
      <div class="hint">小时。留空 = 12 小时；<b>0 = 永不过期</b>；改完点页面最下方「保存到 config.ini」，<b>重启程序</b>生效</div></div>
  </div>
  <div class="bar" style="margin-top:18px;margin-bottom:0">
    <button onclick="changePw()">保存新密码</button>
    <span class="mut grow" id="acctMsg">密码在 config.ini 里只存哈希（<code>pbkdf2-sha256$…</code>），拷走文件也拿不到明文</span>
  </div>
</div>
<div class="bar">
  <button onclick="save()">保存到 config.ini</button>
  <button class="ghost" onclick="location.reload()">放弃修改</button>
  <span class="mut grow" id="path"></span>
</div>
<script>
// 协议卡片：enable = 使能键；能热生效的单独标 hot
const CARDS=[
 {t:'Modbus TCP 从站', d:'把点位映射成 Modbus 寄存器/线圈，供 Modbus Poll、组态、触摸屏读取', e:'mbtcp使能',
  f:[['mbtcp地址','监听地址','0.0.0.0 表示所有网卡'],['mbtcp端口','监听端口','默认 502']]},
 {t:'MQTT 上报', d:'按固定间隔把全量数据发布到 broker，并接收下发写入', e:'MQTT使能',
  f:[['地址','服务器地址',''],['端口','服务器端口','默认 1883'],['发布主题','发布主题',''],['订阅主题','订阅主题',''],
     ['ID','客户端 ID','留空或填 default = 自动生成「s7gw-随机6位」。它是 MQTT 会话标识，同机多实例必须各不相同，否则会互相踢下线'],
     ['设备ID','设备 ID','按它分层出 <订阅主题>/<设备ID>/cmd、/resp、/state 三条子主题，也是远程台里显示的名字；留空或填 default = 自动生成「主机名-随机6位」并写回配置文件'],
     ['上报间隔','上报间隔（秒）','0 = 只变化上报（有点位变化才发，只带变化的点）；>0 = 按该秒数定时发全量'],
     ['MQTT单包上限','单包上限（字节）','点表上千点时一帧可能 30KB+；默认 262144'],
     ['MQTT分片字节','分片字节（0=不分片）','broker 限包时填 8000 之类，超阈值的一帧自动切片'],
     ['是否使用加密','使用 TLS（1=是）','暂只提示，不启动 TLS']]},
 {t:'远程管理（被管）', d:'让别人通过 MQTT 看/传本机文件、读写 config.ini、重启本机。注意：<b>心跳不依赖这个开关</b>——只要 MQTT 上报开着，远程台就能看到本机在线；但要"看配置/传文件"必须把这个开关打开', e:'远程管理使能',
  f:[['远程密码','远程密码','远程重启（restart@密码）和远程管理都用它；两边填一样的，留空 = 不校验'],
     ['远程管理允许写','允许写（1=是）','上传/删除/改名/建目录；0 = 只读（只能看和下载）'],
     ['远程管理根目录','根目录','留空 = 程序所在目录，所有路径都被钉在这个目录里'],
     ['远程管理最大文件','单文件上限（MB）','默认 8'],
     ['远程管理分块字节','分块字节','一次读/回传的字节数，要比 broker 单包上限小；默认 6000'],
     ['远程操作台使能','当操作台（1=开）','1 = 本机也能去操作别的网关（多一条 MQTT 连接，订阅 <订阅主题>/+/state）。纯网关填 0，省一条连接']]},
 {t:'IEC 104 从站', d:'遥信/遥测/遥控；dint、dword 不上送（转短浮点会丢精度）', e:'iec104使能',
  f:[['iec104地址','监听地址',''],['iec104端口','端口','默认 2404'],['iec104公共地址','公共地址','默认 1']]},
 {t:'BACnet/IP 从站', d:'给楼宇自控（BMS / 冷热站群控 / 能耗平台）读点位：Who-Is 发现、读属性、读多属性、写设定值。对象实例号取点表第 10 列「BACnet实例」，该列留空则回退用第 6 列（IEC104 地址那一列）：bool→BI/BV，数值→AI/AV，读写点自动变 Value 类型', e:'bacnet使能',
  f:[['bacnet地址','监听地址','0.0.0.0 = 所有网卡（要收广播 Who-Is 必须这样绑）'],
     ['bacnet端口','端口','标准 47808；被现场其它 BACnet 软件占用时改（如 47809），BMS 侧要填一样的端口'],
     ['bacnet设备实例','设备实例号','BMS 设备树里的设备号，同网段不能重复（0~4194302）'],
     ['bacnet设备名','设备名','BMS 里显示的名字，如 三号楼冷站网关'],
     ['bacnet厂商ID','厂商 ID','999 = 未注册的自用号；正式项目填 BACnet 协会分配号'],
     ['bacnet中文编码','中文编码（ucs2/gbk/utf8）','客户端里中文名乱码就换一个试试（需重启）：ucs2（默认，字符集 5 + UTF-16BE，YABE 这类客户端不认）、gbk（字符集 1，国内扫描/组态工具多数按 GBK 解）、utf8（字符集 0 + UTF-8，国际上最通用）。三种都不行就先用英文/拼音给点位名，中文写进点位描述']]},
 {t:'WebAPI（数据接口）', d:'给组态/上位机用：/get /post /set /points /health。可以单独关掉，管理页面照常能开', e:'webApi使能',
  f:[['webApi地址','监听地址','0.0.0.0 表示所有网卡'],['webApi端口','端口','默认 5100']]},
 {t:'管理界面（页面）', d:'当前这个页面所在的服务：欢迎/配置/实时/历史 + /api + /ws。和 WebAPI 同端口时自动合并', e:'管理服务使能', edef:'1',
  f:[['管理服务地址','监听地址','留空 = 跟随 WebAPI 地址'],['管理服务端口','端口','默认 5008（与原版 data_viewer 一致）'],
     ['管理服务路由','页面路由前缀','留 / 表示根路径，如 /gw']]},
 {t:'历史归档（SQLite）', d:'按周期写库，供历史页查询；开关实时生效，不用重启', e:'归档使能', hot:true,
  f:[['归档周期','归档周期（秒）','最小落库间隔 60 秒：小于 60 时先存内存缓存、满一分钟批量写库；退出/关闭归档/PLC 掉线前会先落库再断连接']]},
];
const GENERAL=[
 ['读取频率','读取频率（秒）','PLC 采集周期（需重启）'],
 ['读取块大小','单块最大字节（0=不限）','稀疏点表填 50 之类：0 号和 1000 号两个点就拆成两条读指令，不再整段读 1000 字节（需重启）'],
 ['重连间隔','重连间隔（秒）','PLC 掉线后等多久重连，别设太小'],
 ['写入日志使能','写入日志（1=记录）','写 plc 的流水记到 logs/write.log，需重启'],
 ['控制台行数','控制台行数（0=不限）','限行模式下每屏只保留最近 N 行，横幅常驻，需重启'],
 // v0.12.4：日志降噪窗口（端口占用、掉线这类告警多久才允许再写一次）
 ['日志重复抑制分钟','重复告警间隔（分钟）','相同 WARN/ERROR 在这段时间内只写一次（默认 30）；填 0 = 同一句话只报一次，恢复前不再写；INFO 固定 60 秒（需重启）'],
 // v0.11.1：MC 的两个全局项挪到页面上，现场调字节序不用再手改 config.ini
 ['MC端口','MC 默认端口（留空=5007）','三菱 MC 的 TCP 端口；某台设备 IP 写成 ip:端口 时以 IP 为准（需重启）'],
 ['MC字节序','MC 字节序（le/le-hi/be/be-hi）','16 位与 32 位数值的拼接方式，默认 le。读数明显不对就按 le→be→le-hi→be-hi 依次试；位软元件 M/X/Y/B/L/S 的 0/1 不受这一项影响（需重启）'],
];
let cfg=null;
const esc=s=>String(s==null?'':s).replace(/[&<>"]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));

// 从 /api/config 的 entries 里取键值（键不存在时用默认值）
function val(key,def){const e=(cfg.entries||[]).find(x=>x.key===key);return e?e.value:def;}

function fieldHtml(k,label,hint){
  return `<div class="fld"><label class="f">${label||k}</label>
    <input type="text" data-key="${k}" value="${esc(val(k,''))}" placeholder="${esc(val(k,''))}">
    ${hint?`<div class="hint">${hint}</div>`:''}</div>`;
}

function renderCards(){
  document.getElementById('cards').innerHTML=CARDS.map(c=>`
    <div class="card" style="margin:0">
      <div class="head"><h2>${c.t}</h2>
        <label class="sw"><input type="checkbox" data-key="${c.e}" ${val(c.e,c.edef||'0')==='1'?'checked':''}>
        <span></span></label></div>
      <p class="desc">${c.d}${c.hot?'　<span class="tag">即时生效</span>':'　<span class="tag">需重启</span>'}</p>
      ${c.f.map(([k,l,h])=>fieldHtml(k,l,h)).join('')}
    </div>`).join('');
  document.getElementById('general').innerHTML=GENERAL.map(([k,l,h])=>fieldHtml(k,l,h)).join('');
}

function plcRow(i,p){
  const on=p.enabled!==false;   // 缺省启用（老配置里没有这个字段）
  // v0.10.1：协议列。空串与 s7 等价（写回时只有非 s7 才输出第 7 个字段，老配置格式不变）
  const proto=(p.protocol||'').trim()||'s7';
  const opt=(v,t)=>`<option value="${v}" ${proto===v?'selected':''}>${t}</option>`;
  return `<tr data-i="${i}" class="${on?'':'off'}">
    <td><label class="sw"><input type="checkbox" data-p="enabled" ${on?'checked':''}><span></span></label></td>
    <td><input type="text" data-p="name" value="${esc(p.name)}" style="min-width:110px"></td>
    <td><input type="text" data-p="ip" value="${esc(p.ip)}" style="min-width:130px"></td>
    <td><input type="number" data-p="mb_id" value="${esc(p.mb_id)}" style="width:80px"></td>
    <td><select data-p="protocol" style="width:150px" title="s7=西门子；cip=罗克韦尔 PLC（可浏览标签）；cip-np=罗克韦尔非 PLC（预置标签/对象寻址）；mc=三菱 MC（3E 帧，软元件 D/M/X/Y…）">
      ${opt('s7','s7（西门子）')}${opt('cip','cip（PLC）')}${opt('cip-np','cip-np（非PLC）')}${opt('mc','mc（三菱 MC）')}
    </select></td>
    <td><input type="number" data-p="rack" value="${esc(p.rack)}" style="width:70px" title="S7：机架号；CIP：背板端口（ControlLogix 一般 1，直连填 0）；MC：网络号（直连填 0）"></td>
    <td><input type="number" data-p="slot" value="${esc(p.slot)}" style="width:70px" title="S7：卡槽号；CIP：CPU 槽号（直连填 0）；MC：目标站号（直连填 0）"></td>
    <td><input type="text" data-p="csv" value="${esc(p.csv)}" style="min-width:180px"></td>
    <td><button class="ghost" onclick="this.closest('tr').remove()">删除</button></td>
  </tr>`;
}
function renderPlcs(){
  // 注意：不能写成 .map(plcRow)——Array.map 会把 (元素, 下标) 传进去，
  // 而 plcRow 的签名是 (下标, 元素)，直接传就会把"元素"当成下标，字段全空。
  document.getElementById('plcs').innerHTML=(cfg.plcs||[]).map((p,i)=>plcRow(i,p)).join('')
    || `<tr><td colspan="9" class="mut">还没有 PLC（列表允许为空）：点右上角"新增一台"，填好 IP 和点位表后保存，网关会自动重启并开始转发</td></tr>`;
  // 停用的行整行淡化，一眼看出这台不采
  document.querySelectorAll('#plcs tr[data-i]').forEach(tr=>{
    const cb=tr.querySelector('input[data-p="enabled"]');
    const sync=()=>{tr.style.opacity=cb.checked?'1':'.45';};
    cb.onchange=sync;sync();
  });
}
function addPlc(){
  const tb=document.getElementById('plcs');
  if(tb.querySelector('.mut')) tb.innerHTML='';
  tb.insertAdjacentHTML('beforeend',plcRow(tb.children.length,{name:'',ip:'',mb_id:1,rack:0,slot:1,csv:'ztest.csv',protocol:'s7',enabled:true}));
}

async function load(){
  spin(true);
  try{
    cfg=await jget('/api/config');
    if(cfg.note){toast('配置有告警：'+cfg.note,true);}
    document.getElementById('path').textContent=cfg.path;
    renderCards();renderPlcs();
    // 账户卡片是静态 HTML（不在 renderCards 里），会话时长要单独回填：
    // 文件里没这个键就留空（保存时不会硬塞一个默认值进去）
    const ttl=document.getElementById('acctTtl');
    if(ttl) ttl.value=val('Web会话时长','');
  }catch(e){toast('读取配置失败：'+e,true);}
  spin(false);
}

async function save(){
  const known=new Set((cfg.entries||[]).map(e=>e.key));
  const entries={};
  document.querySelectorAll('input[data-key]').forEach(el=>{
    if(el.type==='checkbox'){ entries[el.dataset.key]=el.checked?'1':'0'; return; }
    const v=el.value.trim();
    // 输入框留空且原文件里没有这个键：不要往 config.ini 里塞一个空的键（宁可保持默认值）
    if(v==='' && !known.has(el.dataset.key)) return;
    entries[el.dataset.key]=v;
  });
  const plcs=[...document.querySelectorAll('#plcs tr[data-i]')].map(tr=>{
    const o={};tr.querySelectorAll('input[data-p],select[data-p]').forEach(el=>{
      if(el.type==='checkbox'){o[el.dataset.p]=el.checked;return;}   // 启用开关是布尔
      o[el.dataset.p]=el.value.trim();
    });
    o.mb_id=parseInt(o.mb_id||'0',10);o.rack=parseInt(o.rack||'0',10);o.slot=parseInt(o.slot||'0',10);
    return o;
  });
  if(!plcs.length){toast('至少保留一台 PLC',true);return;}
  spin(true);
  try{
    const r=await fetch(BASE+'/api/config',{method:'POST',headers:{'Content-Type':'application/json'},
      body:JSON.stringify({entries,plcs})});
    const j=await r.json();
    if(!j.ok) throw new Error(j.error||'保存失败');
    // action 三分类（v0.8.7）：none / hot（运行期生效）/ service（只热重启对应服务）/
    // restart（需要重启进程，看门狗会拉回）/ manual（需要重启但没人拉起，只能手动）
    if(j.warning){toast('已保存，但有问题：'+j.warning,true);}
    else if(j.action==='restart'){
      // 会话在内存里，重启后一定失效：盖住页面 + 等起来后回登录页
      spin(false);
      rebootMask('配置已保存，网关正在重启…\n起来后会自动回到登录页');
      waitBackThenLogin();
      return;
    }else if(j.action==='manual'){
      toast((j.note||'已保存，但需要重启程序才能生效')+'（当前没有看门狗托管，请手动重启）',true);
    }else if(j.action==='service'&&j.restarted&&j.restarted.length){
      toast('已保存到 config.ini，已热重启：'+j.restarted.join('、')+'（采集与 PLC 连接未中断）');
    }else if(j.restarted&&j.restarted.length){
      toast('已保存到 config.ini，并已热重启：'+j.restarted.join('、'));
    }else if(typeof j.archive_closed==='number'){
      // 关掉归档时后端会真的断库（v0.8.8），这里把"断了几个"明说出来，别让人去资源管理器猜
      toast(j.archive_closed>0
        ? '已保存：归档已关闭，已断开 '+j.archive_closed+' 个历史库连接（-wal/-shm 已清理）'
        : '已保存：归档已关闭（当时没有打开的库连接）');
    }else{
      toast('已保存到 config.ini（运行期参数已生效，无需重启）');
    }
    cfg=await jget('/api/config');renderCards();renderPlcs();
    // 保存后重新回填"会话有效期"（它在账户卡片里，不在 renderCards 的范围内）
    const t2=document.getElementById('acctTtl');
    if(t2) t2.value=val('Web会话时长','');
  }catch(e){toast('保存失败：'+e.message,true);}
  spin(false);
}
// ---- 登录账户：显示账户名 + 改密码（改完要重新登录）----
async function loadMe(){
  const msg=document.getElementById('acctMsg');
  try{
    const me=await jget('/api/me');
    document.getElementById('acctUser').value=me.user;
    if(me.default_password){
      msg.innerHTML='<span class="err">当前还是默认密码 admin，建议马上改掉</span>';
    }else{
      msg.innerHTML='密码在 config.ini 里只存哈希（<code>pbkdf2-sha256$…</code>），拷走文件也拿不到明文';
    }
  }catch(e){
    // 以前这里是空的：取不到账户时页面一片安静，用户只会觉得"识别不到"
    if(msg) msg.innerHTML='<span class="err">读取账户信息失败：'+esc(e.message||e)+'（可能要重新登录）</span>';
    const u=document.getElementById('acctUser');
    if(u) u.value='（读取失败）';
  }
}
async function changePw(){
  const oldPw=document.getElementById('acctOld').value;
  const a=document.getElementById('acctNew').value;
  const b=document.getElementById('acctNew2').value;
  const msg=document.getElementById('acctMsg');
  if(!oldPw){msg.innerHTML='<span class="err">请先填原密码</span>';return;}
  if(!a){msg.innerHTML='<span class="err">新密码不能为空</span>';return;}
  if(a!==b){msg.innerHTML='<span class="err">两次输入的新密码不一样</span>';return;}
  // 先给个"正在提交"的反馈：PBKDF2 要算 60ms 左右，慢一点的机器上不至于像"点了没反应"
  msg.innerHTML='<span class="mut">正在提交…</span>';
  spin(true);
  try{
    const r=await fetch(BASE+'/api/password',{method:'POST',headers:{'Content-Type':'application/json'},
      body:JSON.stringify({old:oldPw,new:a})});
    const j=await r.json();
    if(!j.ok) throw new Error(j.error||'修改失败');
    msg.innerHTML='<span class="ok">'+(j.warning||j.msg||'已修改')+'</span>';
    toast(j.warning||j.msg||'密码已修改，请重新登录');
    // 密码改了所有会话作废：1.2 秒后自动回登录页
    setTimeout(()=>{location=BASE+'/login';},1200);
  }catch(e){msg.innerHTML='<span class="err">'+esc(e.message)+'</span>';toast(e.message,true);}
  spin(false);
}
load();
loadMe();
</script>
"##;
    shell("参数配置", base, "/config", &body, console)
}

/// 实时数据页：WebSocket 推送 + 自选点位（选择记在浏览器 localStorage）
pub fn realtime(base: &str, console: bool) -> String {
    let body = r##"
<div class="two2" id="two">
  <div class="card" style="margin:0">
    <div class="head"><h2>显示点位</h2>
      <button class="ghost" onclick="pick(null,true)">全选</button>
      <button class="ghost" onclick="pick(null,false)">清空</button></div>
    <p class="desc">勾选要看的点位，选择记在本机浏览器；每台设备也有一组自己的全选/取消。
      卡片太窄时拖右边的竖条加宽（宽度也记在浏览器里）。</p>
    <div class="sel-list" id="sel"><span class="mut">正在加载点表…</span></div>
  </div>
  <!-- 拖拽条：调左栏宽度，长点位名不再挤成一团 -->
  <div class="split" id="split" title="左右拖动调整宽度"></div>
  <div class="card" style="margin:0">
    <div class="head"><h2>实时值</h2><span class="mut" style="font-size:12px" id="tick">—</span></div>
    <p class="desc">WebSocket 推送，约 2 次/秒；离线 PLC 的值显示为 —。表头"点位"右侧的竖条可拖宽该列</p>
    <div class="tbl-wrap">
      <table id="rtTab" style="table-layout:fixed">
        <colgroup>
          <col style="width:110px">
          <col id="colName" style="width:var(--namew,280px)">
          <col style="width:90px">
          <col style="width:120px">
          <col>
        </colgroup>
        <thead><tr><th>PLC</th><th>点位<span class="rs" id="rsName" title="拖动调整列宽"></span></th>
          <th>类型</th><th>地址</th><th>值</th></tr></thead>
        <tbody id="rows"><tr><td colspan="5" class="mut">等待数据…</td></tr></tbody></table>
    </div>
  </div>
</div>
<script>
const KEY='s7gw.rt.sel';
let meta=[];          // [{plc,points:[{name,type,addr,area,byte,bit}]}]
let sel=new Set(JSON.parse(localStorage.getItem(KEY)||'[]'));
let latest={};        // plc -> {online, values}

function saveSel(){localStorage.setItem(KEY,JSON.stringify([...sel]));syncBox();drawRows();}
function key(plc,p){return plc+'@'+p;}

// ---- 列宽可调：左栏宽度（--leftw）与"点位"列宽度（--namew），都记在 localStorage ----
// 为什么做：点位名一长（"三号机_冷冻水泵_运行反馈"），250px 的左栏和默认表宽会挤成两行，
// 现场根本对不上号。宽度让用户自己拖，比猜一个"合适值"靠谱。
(function(){
  const two=document.getElementById('two');
  const lw=parseInt(localStorage.getItem('s7gw.rt.leftw')||'0');
  if(lw>0) two.style.setProperty('--leftw',lw+'px');
  const nw=parseInt(localStorage.getItem('s7gw.rt.namew')||'0');
  if(nw>0) document.documentElement.style.setProperty('--namew',nw+'px');

  // 通用拖拽：md=按下时的 mousedown 事件，get/set 读写目标宽度
  function drag(handle,get,set,min,max,keyName){
    if(!handle) return;
    handle.addEventListener('mousedown',ev=>{
      ev.preventDefault();ev.stopPropagation();
      const x0=ev.clientX, w0=get();
      const mv=e=>set(Math.max(min,Math.min(max,w0+e.clientX-x0)));
      const up=()=>{
        document.removeEventListener('mousemove',mv);
        document.removeEventListener('mouseup',up);
        document.body.style.cursor='';
        localStorage.setItem(keyName,Math.round(get()));
      };
      document.addEventListener('mousemove',mv);
      document.addEventListener('mouseup',up);
      document.body.style.cursor='col-resize';
    });
  }
  drag(document.getElementById('split'),
    ()=>parseInt(getComputedStyle(two).getPropertyValue('--leftw'))||320,
    w=>two.style.setProperty('--leftw',w+'px'),220,760,'s7gw.rt.leftw');
  drag(document.getElementById('rsName'),
    ()=>parseInt(getComputedStyle(document.documentElement).getPropertyValue('--namew'))||280,
    w=>document.documentElement.style.setProperty('--namew',w+'px'),140,640,'s7gw.rt.namew');
})();

function drawSel(){
  const el=document.getElementById('sel');
  if(!meta.length){el.innerHTML='<span class="mut">点表为空</span>';return;}
  el.innerHTML=meta.map(m=>{
    const n=m.points.length, on=m.points.filter(p=>sel.has(key(m.plc,p.name))).length;
    return `<div class="grp" data-plc="${m.plc}" style="display:flex;align-items:center;gap:8px">
      <span style="flex:1">${m.plc} <span class="mut">（已选 ${on}/${n}）</span></span>
      <a href="javascript:void 0" onclick="pick('${m.plc}',true)" style="font-size:11.5px">全选</a>
      <span class="mut">/</span>
      <a href="javascript:void 0" onclick="pick('${m.plc}',false)" style="font-size:11.5px">取消</a>
    </div>`+m.points.map(p=>{
      const k=key(m.plc,p.name);
      return `<label><input type="checkbox" data-k="${k}" ${sel.has(k)?'checked':''}>
        ${p.name} <span class="mut">${p.type} · ${p.addr}</span></label>`;
    }).join('');
  }).join('');
  el.querySelectorAll('input[data-k]').forEach(cb=>{
    cb.onchange=()=>{cb.checked?sel.add(cb.dataset.k):sel.delete(cb.dataset.k);saveSel();};
  });
  syncBox();
}

// 把 sel 的状态刷回所有复选框（不重排 DOM，避免滚动位置跳走）
function syncBox(){
  document.querySelectorAll('#sel input[data-k]').forEach(cb=>{cb.checked=sel.has(cb.dataset.k);});
  document.querySelectorAll('#sel .grp').forEach(g=>{
    const plc=g.dataset.plc;
    const m=meta.find(x=>x.plc===plc);if(!m)return;
    const on=m.points.filter(p=>sel.has(key(plc,p.name))).length;
    const tag=g.querySelector('.mut');
    if(tag) tag.textContent=`（已选 ${on}/${m.points.length}）`;
  });
}

// plc 为 null 表示"全部设备"
function pick(plc,on){
  meta.filter(m=>!plc||m.plc===plc).forEach(m=>m.points.forEach(p=>{
    const k=key(m.plc,p.name);
    on?sel.add(k):sel.delete(k);
  }));
  saveSel();
  // 勾选状态由 syncBox 统一刷新——之前"全选无效"就是这里各改各的，DOM 和 sel 不同步
}
function fmt(v){
  if(v===null||v===undefined) return '<span class="mut">—</span>';
  if(typeof v==='boolean') return v?'<span class="ok">1</span>':'0';
  return `<span class="mono">${v}</span>`;
}
function drawRows(){
  const tb=document.getElementById('rows');
  if(!sel.size){tb.innerHTML='<tr><td colspan="5" class="mut">左边勾选点位后在这里看实时值</td></tr>';return;}
  const out=[];
  meta.forEach(m=>{
    const st=latest[m.plc]||{online:false,values:{}};
    m.points.forEach(p=>{
      const k=key(m.plc,p.name);
      if(!sel.has(k))return;
      out.push(`<tr><td><span class="dot ${st.online?'on':''}"></span>${m.plc}</td>
        <td>${p.name}</td><td class="mut">${p.type}</td><td class="mono mut">${p.addr}</td>
        <td>${st.online?fmt(st.values[p.name]):'<span class="mut">—</span>'}</td></tr>`);
    });
  });
  tb.innerHTML=out.join('')||'<tr><td colspan="5" class="mut">没有匹配的点位</td></tr>';
}

(async()=>{
  try{
    // /points 也是根路径接口（组态软件同样用它），这里直接写绝对路径
    const p=await (await fetch('/points',{cache:'no-store'})).json();
    meta=(p.plcs||[]).map(x=>({plc:x.plc,points:x.points}));
    // 第一次进来默认勾上前 10 个点，免得一片空白
    if(!sel.size) meta.forEach(m=>m.points.slice(0,10).forEach(pt=>sel.add(key(m.plc,pt.name))));
    drawSel();drawRows();
  }catch(e){document.getElementById('sel').innerHTML='<span class="err">读点表失败：'+e+'</span>';}

  const proto=location.protocol==='https:'?'wss://':'ws://';
  let ws,retry=1000;
  function conn(){
    // WebSocket 固定在根路径 /ws，不跟路由前缀走（前缀只影响页面与 /api）
    ws=new WebSocket(proto+location.host+'/ws');
    ws.onopen=()=>{retry=1000;};
    ws.onmessage=ev=>{
      const m=JSON.parse(ev.data);
      latest={};
      (m.plcs||[]).forEach(p=>latest[p.name]={online:p.online,values:p.values||{}});
      document.getElementById('tick').textContent='更新于 '+m.ts;
      drawRows();
    };
    ws.onclose=()=>{
      document.getElementById('status').textContent='推送断开';
      setTimeout(conn,retry);retry=Math.min(retry*2,10000);
    };
  }
  conn();
})();
</script>
"##;
    shell("实时数据", base, "/realtime", &body, console)
}

/// 历史查询页：库/表/时间/列 自选，每页 100 行，大数据量时转圈
pub fn history(base: &str, console: bool) -> String {
    let body = r##"
<div class="card">
  <div class="bar">
    <div><label class="f">数据库（PLC）</label><select id="db" style="min-width:170px"></select></div>
    <div><label class="f">数据表</label><select id="table" style="min-width:170px"></select></div>
    <div><label class="f">起始时间</label><input type="datetime-local" id="from" step="1" style="width:210px"></div>
    <div><label class="f">结束时间</label><input type="datetime-local" id="to" step="1" style="width:210px"></div>
    <div style="align-self:flex-end"><button onclick="query(0)">查询</button></div>
    <div style="align-self:flex-end"><button class="ghost" onclick="exportCsv()">导出 CSV</button></div>
  </div>
</div>
<div class="card">
  <div class="head"><h2>显示列</h2>
    <button class="ghost" onclick="allCols(true)">全选</button>
    <button class="ghost" onclick="allCols(false)">只看时间</button></div>
  <div class="desc">点表里每个点位对应一列，列多时先取消全选再挑要看的几列，页面会快很多；导出的 CSV 也只含勾选的列。
  <b>勾选状态按「库 + 表」记在浏览器里</b>，下次进来不用重选；<b>趋势图最多同时画 8 条线</b>（超过只画勾选的前 8 列）。</div>
  <div id="cols" class="sel-list" style="max-height:150px;display:flex;flex-wrap:wrap;gap:2px 14px"></div>
</div>
<div class="card">
  <div class="head"><h2>趋势图</h2>
    <!-- v0.12.0：纵轴可缩放。手机上没法用滚轮，给一对按钮 + 复位 -->
    <button class="ghost" id="yIn" style="padding:4px 10px;font-size:12px" title="纵轴放大（鼠标滚轮向上也行）">纵轴＋</button>
    <button class="ghost" id="yOut" style="padding:4px 10px;font-size:12px" title="纵轴缩小（鼠标滚轮向下也行）">纵轴－</button>
    <button class="ghost" id="yRst" style="padding:4px 10px;font-size:12px" title="恢复自动范围（双击图表也行）">复位</button>
    <select id="ctype" style="width:110px">
      <option value="line">折线图</option><option value="bar">柱状图</option></select>
    <select id="bucket" style="width:150px">
      <option value="auto" selected>颗粒度：自动</option>
      <option value="1">1 秒</option><option value="5">5 秒</option><option value="10">10 秒</option>
      <option value="30">30 秒</option><option value="60">1 分钟</option><option value="300">5 分钟</option>
      <option value="900">15 分钟</option><option value="3600">1 小时</option><option value="86400">1 天</option>
    </select>
  </div>
  <div class="desc" id="chartInfo">按上方勾选的数据列画图；鼠标滚轮可缩放纵轴，双击图表恢复自动范围</div>
  <div class="legend" id="legend"></div>
  <div class="chart-wrap" id="chartWrap">
    <div class="mut" id="chartMsg">查询后显示趋势</div>
    <div class="ctip" id="ctip"></div>
  </div>
</div>
<div class="card">
  <div class="tbl-wrap"><table>
    <thead><tr id="thead"></tr></thead><tbody id="tbody">
      <tr><td class="mut">先选库表再点查询</td></tr></tbody>
  </table></div>
  <!-- 分页按钮放在数据表格下方：看完整屏数据滚到底就是翻页，不用再滚回顶部 -->
  <div class="pager">
    <span class="mut" id="sum">每页 100 行</span>
    <div class="grow"></div>
    <button class="ghost" id="prev" onclick="query(page-1)">上一页</button>
    <span class="mut">第</span>
    <input type="number" id="pg" min="1" value="1">
    <span class="mut" id="pgTotal">/ 1 页</span>
    <button class="ghost" onclick="jump()">跳转</button>
    <button class="ghost" id="next" onclick="query(page+1)">下一页</button>
    <select id="ps" style="width:120px">
      <option value="50">每页 50 行</option>
      <option value="100" selected>每页 100 行</option>
      <option value="200">每页 200 行</option>
      <option value="500">每页 500 行</option>
    </select>
  </div>
</div>
<script>
let PAGE=100;
let page=0,total=0,cols=[],shown=[],cache={};
let chartData=null;
// v0.12.0：趋势图纵轴缩放状态。
//   yAuto = 本次数据的"自动范围"（min/max 加 8% 余量）
//   yView = 用户缩放后的固定区间；null 表示仍按自动范围画
// 换数据（重新查询 / 切换颗粒度 / 清空）时复位，否则会拿上一批数据的比例去套新数据
let yView=null,yAuto=null;
const COLORS=['#1664ff','#00b42a','#ff7d00','#f53f3f','#8f5cf7','#00b6c9','#b5a200','#e6459b'];
const TSCOLS=['id','record_date','record_time'];
const esc=s=>String(s==null?'':s).replace(/[&<>]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;'}[c]));

async function boot(){
  spin(true);
  try{
    const d=await jget('/api/dbs');
    if(d.error){document.getElementById('sum').textContent=d.error;spin(false);return;}
    const db=document.getElementById('db');
    db.innerHTML=(d.dbs||[]).map(x=>`<option value="${esc(x.name)}">${esc(x.name)}（${(x.size/1024).toFixed(0)} KB）</option>`).join('')
      || '<option value="">（没有库）</option>';
    db.onchange=loadTables;await loadTables();
  }catch(e){toast('读库列表失败：'+e,true);}
  spin(false);
}
async function loadTables(){
  const db=document.getElementById('db').value;
  const t=document.getElementById('table');
  const d=await jget('/api/tables?db='+encodeURIComponent(db));
  t.innerHTML=(d.tables||[]).map(x=>`<option>${esc(x)}</option>`).join('')||'<option value="">（没有表）</option>';
  t.onchange=prepareTable;   // 切表只准备"显示列"，数据等点查询（v0.9.2）
  await prepareTable();
}
// 换库/换表：清空数据区，只把"显示列"准备好（默认勾 id/日期/时间）
//
// 现场要求：点表时不要立刻刷数据（大数据表一查就是几秒），先让人看到能勾什么，
// 点「查询」才查。勾选状态按"库.表"记在浏览器本地，下次进来不用重挑。
async function prepareTable(){
  const db=document.getElementById('db').value,t=document.getElementById('table').value;
  cache=null;cols=[];shown=[];
  document.getElementById('thead').innerHTML='';
  document.getElementById('tbody').innerHTML='<tr><td class="mut">点「查询」显示数据</td></tr>';
  document.getElementById('sum').textContent='每页 '+PAGE+' 行';
  document.getElementById('pg').value=1;document.getElementById('pgTotal').textContent='/ 1 页';
  document.getElementById('prev').disabled=true;document.getElementById('next').disabled=true;
  chartClear('点「查询」后显示趋势');
  if(!db||!t){document.getElementById('cols').innerHTML='<span class="mut">先选数据库和数据表</span>';return;}
  loadTime(db,t);   // 恢复这张表上次用的时间范围
  spin(true);
  try{
    // 只要列名：limit=1 + count=0，后端不会为这一次扫全表
    const d=await jget('/api/history?'+qs({limit:1,offset:0,count:0}));
    if(d.error){document.getElementById('cols').innerHTML='<span class="mut">'+esc(d.error)+'</span>';spin(false);return;}
    cols=d.columns||[];
    shown=loadCols(db,t,cols);
    renderCols();
  }catch(e){document.getElementById('cols').innerHTML='<span class="mut">读列失败：'+esc(e)+'</span>';}
  spin(false);
}
// —— 勾选列 / 时间范围 的记忆（localStorage，按 库.表 分开存）——
function colKey(db,t){return 's7gw.cols.'+db+'.'+t;}
function timeKey(db,t){return 's7gw.time.'+db+'.'+t;}
function saveTime(){
  const db=document.getElementById('db').value,t=document.getElementById('table').value;
  if(!db||!t)return;
  try{localStorage.setItem(timeKey(db,t),JSON.stringify({
    f:document.getElementById('from').value,to:document.getElementById('to').value}));}catch(e){}
}
function loadTime(db,t){
  let v=null;
  try{v=JSON.parse(localStorage.getItem(timeKey(db,t))||'null');}catch(e){}
  // 没记忆就清空：切表时沿用上一张表的时间最容易查错区间
  document.getElementById('from').value=(v&&v.f)||'';
  document.getElementById('to').value=(v&&v.to)||'';
}
document.getElementById('from').onchange=saveTime;
document.getElementById('to').onchange=saveTime;
function saveCols(){
  const db=document.getElementById('db').value,t=document.getElementById('table').value;
  if(!db||!t||!cols.length)return;
  try{localStorage.setItem(colKey(db,t),JSON.stringify(shown));}catch(e){}
}
function loadCols(db,t,all){
  let saved=null;
  try{saved=JSON.parse(localStorage.getItem(colKey(db,t))||'null');}catch(e){}
  if(Array.isArray(saved)){
    const keep=saved.filter(c=>all.includes(c));   // 表结构变了（删了点位）就自动丢掉
    if(keep.length)return keep;
  }
  // 没记忆过：默认只勾 id/日期/时间（数据列动辄几十个，全勾会卡）
  const def=all.filter(c=>TSCOLS.includes(c));
  return def.length?def:all.slice(0,2);
}
function renderCols(){
  document.getElementById('cols').innerHTML=cols.map((c,i)=>
    `<label style="display:inline-flex;align-items:center;gap:5px;font-size:13px;margin:2px 8px 2px 0">
      <input type="checkbox" data-c="${i}" ${shown.includes(c)?'checked':''}>${esc(c)}</label>`).join('');
  document.querySelectorAll('#cols input[data-c]').forEach(cb=>{
    cb.onchange=()=>{
      const name=cols[+cb.dataset.c];
      if(cb.checked){if(!shown.includes(name))shown.push(name);}
      else shown=shown.filter(x=>x!==name);
      saveCols();
      draw();   // 表格是本地缓存重绘，不查库
      // v0.9.2：勾字段不再自动重画图（一次就是一次后端聚合查询），
      // 只提示"点了查询才刷新"，把节奏交给人
      if(chartData)chartHint('显示列已改变，点「查询」刷新趋势图');
    };
  });
}
// 全选 / 只看时间
// v0.9.1：以前"只看时间"取的是 cols.slice(0,2)，实际只有 id + record_date，
// 少了 record_time（页面上看着时间是空的），这里改成按时间列名挑，顺序仍按表结构。
function allCols(on){
  shown = on ? [...cols] : cols.filter(c=>TSCOLS.includes(c));
  saveCols();
  renderCols();
  draw();
  if(chartData)chartHint('显示列已改变，点「查询」刷新趋势图');
}
function chartHint(t){const i=document.getElementById('chartInfo');if(i)i.textContent=t;}

function qs(extra){
  const db=document.getElementById('db').value, t=document.getElementById('table').value;
  const f=document.getElementById('from').value, to=document.getElementById('to').value;
  const p=new URLSearchParams({db,table:t,from:f.replace('T',' '),to:to.replace('T',' '),...extra});
  return p.toString();
}
function pages(){return Math.max(1,Math.ceil(total/PAGE));}

async function query(p){
  if(p<0)p=0;
  const db=document.getElementById('db').value,t=document.getElementById('table').value;
  const f=document.getElementById('from').value,to=document.getElementById('to').value;
  if(!db||!t){toast('先选数据库和数据表',true);return;}
  // v0.9.2：不给时间范围就等于扫整库（月度归档几百万行），必须让现场先选时间
  if(!f||!to){toast('请先选择起始时间和结束时间再查询',true);return;}
  if(f>to){toast('起始时间不能晚于结束时间',true);return;}
  saveTime();   // 记下这张表用的时间区间，下次切回来自动填上
  PAGE=parseInt(document.getElementById('ps').value,10)||100;
  spin(true);
  try{
    const d=await jget('/api/history?'+qs({limit:PAGE,offset:p*PAGE,count:1}));
    if(d.error){toast(d.error,true);document.getElementById('tbody').innerHTML='';spin(false);return;}
    page=p;total=d.total||0;
    // 列名已经由 prepareTable 取过；这里兜底（比如直接点查询没切过表）
    if(!cols.length){
      cols=d.columns||[];
      shown=loadCols(db,t,cols);
      renderCols();
    }
    cache=d;
    document.getElementById('sum').textContent='共 '+total+' 条，每页 '+PAGE+' 行';
    document.getElementById('pg').value=page+1;
    document.getElementById('pg').max=pages();
    document.getElementById('pgTotal').textContent='/ '+pages()+' 页';
    document.getElementById('prev').disabled=page<=0;
    document.getElementById('next').disabled=(page+1)*PAGE>=total;
    draw();
  }catch(e){toast('查询失败：'+e,true);}
  spin(false);
  loadChart();   // 图表与表格同条件，但不占分页（后端按时间桶聚合）
}
// 自定义跳页：输入框回车或点"跳转"
function jump(){
  const n=parseInt(document.getElementById('pg').value,10);
  if(!n||n<1){toast('页码要 ≥ 1',true);return;}
  query(Math.min(n-1,pages()-1));
}
document.getElementById('pg').addEventListener('keydown',e=>{if(e.key==='Enter')jump();});
document.getElementById('ps').onchange=()=>query(0);
document.getElementById('ctype').onchange=drawChart;
document.getElementById('bucket').onchange=()=>loadChart();

function draw(){
  const d=cache;if(!d||!d.rows){return;}
  // 只渲染勾选的列，列号从 columns 里找
  const idx=shown.map(n=>d.columns.indexOf(n)).filter(i=>i>=0);
  document.getElementById('thead').innerHTML=shown.map(n=>`<th>${esc(n)}</th>`).join('');
  document.getElementById('tbody').innerHTML=d.rows.map(r=>
    '<tr>'+idx.map(i=>`<td class="mono">${esc(r[i])}</td>`).join('')+'</tr>').join('')
    || `<tr><td colspan="${shown.length||1}" class="mut">没有数据</td></tr>`;
}

// ---------------- 趋势图 ----------------
// 图表最多同时画几条线：颜色只有 8 个，再多线就糊成一团（后端也只按这 8 列聚合）
const CHART_MAX=8;
function chartFields(){
  return shown.filter(c=>!TSCOLS.includes(c)).slice(0,CHART_MAX);
}
function dataCols(){return shown.filter(c=>!TSCOLS.includes(c));}
// 清掉旧图并给出说明
//
// 为什么单独写一个：drawChart() 会把 #chartMsg 元素移除（用 SVG 顶掉它），
// 所以"没有可画的列"时如果只改文案、不删 SVG，旧的图会一直留在页面上——
// 现场表现就是"点只看时间，图表还是全选那一堆线"。
function chartClear(text){
  const wrap=document.getElementById('chartWrap');
  wrap.querySelector('svg')?.remove();
  document.getElementById('legend').innerHTML='';
  // v0.10.4：颗粒度、点数、以及悬停提示框都是"上一张图"的信息，
  // 没数据时必须一起清掉——否则页面写着"这段时间没有数据"，下面却还挂着
  // 上次查询的「颗粒度 5 秒 · 240 个点」，现场会以为这批数据是这个颗粒度采出来的。
  const info=document.getElementById('chartInfo');
  if(info)info.textContent='';
  const tip=document.getElementById('ctip');
  if(tip){tip.style.display='none';tip.innerHTML='';}
  chartData=null;
  yView=null;yAuto=null;
  let m=document.getElementById('chartMsg');
  if(!m){
    wrap.insertAdjacentHTML('afterbegin','<div class="mut" id="chartMsg"></div>');
    m=document.getElementById('chartMsg');
  }
  m.textContent=text;
}
// 图表请求序号：只认最后一次发出的请求，早点发出的过期响应直接丢弃
//
// v0.9.2 修的"偶现没按选中的时间段展示"：连续点查询/改颗粒度/换库表时会有多个
// /api/chart 同时在飞，谁后返回谁覆盖 chartData。旧时间段那一份晚到，就把新图盖掉了。
let chartSeq=0;
async function loadChart(){
  const my=++chartSeq;
  const db=document.getElementById('db').value,t=document.getElementById('table').value;
  const fields=chartFields();
  if(!db||!t){chartClear('先选数据库和数据表');return;}
  // 与查询同一条规矩：没有时间范围的聚合等于扫整库，不画
  if(!document.getElementById('from').value||!document.getElementById('to').value){
    chartClear('先选择起始时间和结束时间再画趋势');
    return;
  }
  if(!fields.length){chartClear('勾选至少一个数据列后显示趋势');return;}
  // 大数据量时后端要算几秒，这里必须有"处理中"的明确反馈，否则像卡死了
  chartClear('处理中…（数据量大时稍等）');
  spin(true);
  try{
    const d=await jget('/api/chart?'+qs({fields:fields.join(','),
      bucket:document.getElementById('bucket').value,points:240}));
    if(my!==chartSeq)return;                 // 有更新的请求在跑，这份丢掉
    if(d.error){chartClear('画图失败：'+d.error);spin(false);return;}
    // 新数据进来，纵轴回到自动范围（上一批的缩放比例对新数据没有意义）
    yView=null;
    chartData=d;
    drawChart();
  }catch(e){if(my===chartSeq)chartClear('画图失败：'+e);}
  if(my===chartSeq)spin(false);
}

// 这一列是整数还是浮点：后端按点表 dtype 给（kinds 与 fields 同序）
// 拿不到就按浮点处理——宁可多显示小数，也不要把温度截成整数
function kindOf(i){
  const k=chartData&&chartData.kinds&&chartData.kinds[i];
  return k==='int'?'int':'real';
}
function fmtNum(v,kind){
  if(v===null||v===undefined) return '—';
  // 整数列（Bool/Byte/Int/Word/DInt/DWord）：一律不带小数点
  // 聚合值可能是 12.4（AVG），四舍五入到 12；显示成 12.40 才是真的错
  if(kind==='int') return String(Math.round(v));
  const a=Math.abs(v);
  // 小数位按量级收敛，但千位以上也保留 1 位（1234.56 直接写 1235 会把小数抹掉）
  let s=a>=10000?v.toFixed(0):(a>=1000?v.toFixed(1):(a>=1?v.toFixed(2):v.toFixed(3)));
  // 去掉多余的 0：12.30→12.3，12.00→12（浮点列也不能显示成 12.00）
  return String(Number(s));
}

function drawChart(){
  const wrap=document.getElementById('chartWrap');
  const ctip=document.getElementById('ctip');
  const D=chartData;
  document.getElementById('legend').innerHTML='';
  if(!D||!D.times||!D.times.length){
    chartClear('这段时间没有数据');
    return;
  }
  const n=D.times.length, F=D.fields.length;
  const W=1000,H=340,L=64,R=18,T=14,B=44;
  const iw=W-L-R, ih=H-T-B;
  const flat=[];
  D.values.forEach(arr=>arr.forEach(v=>{if(v!==null&&v!==undefined)flat.push(v);}));
  let lo=Math.min(...flat), hi=Math.max(...flat);
  if(!isFinite(lo)){lo=0;hi=1;}
  if(hi===lo){hi=lo+1;lo=lo-1;}
  const pad=(hi-lo)*0.08; lo-=pad; hi+=pad;
  // 记录"自动范围"：纵轴缩放的上下限与复位都以它为基准
  yAuto={lo,hi};
  // 用户缩放过的区间优先（比如盯 22~26℃ 这一段，不想被 0℃ 的离群点拉平）
  if(yView&&yView.hi>yView.lo){lo=yView.lo;hi=yView.hi;}
  const X=i=>L+(n===1?iw/2:(i/(n-1))*iw);
  const Y=v=>T+ih-(v-lo)/(hi-lo)*ih;

  let s='';
  // 全部列都是整数时，纵轴刻度也按整数标（否则会出现 0.5/1.5 这种不可能的值）；
  // 四舍五入后可能撞出同样的标签（12.3/12.6 都变 13），重复的就留空不画
  const allInt=D.fields.every((f,i)=>kindOf(i)==='int');
  let lastLab='';
  // 横向网格 + 纵轴刻度（4 格）
  for(let g=0;g<=4;g++){
    const v=lo+(hi-lo)*g/4, y=Y(v);
    s+=`<line x1="${L}" y1="${y.toFixed(1)}" x2="${W-R}" y2="${y.toFixed(1)}" stroke="var(--line)" stroke-width="1"/>`;
    let lab=fmtNum(v,allInt?'int':'real');
    if(allInt){
      if(lab===lastLab) lab='';
      else lastLab=lab;
    }
    if(lab) s+=`<text x="${L-8}" y="${(y+4).toFixed(1)}" text-anchor="end" fill="var(--mut)" font-size="11">${lab}</text>`;
  }
  // 横轴时间：首/中/尾三处，避免标签糊在一起
  [0,Math.floor((n-1)/2),n-1].forEach((i,k)=>{
    if(i<0)return;
    const t=(D.times[i]||'').slice(5,16);   // 去掉年份，MM-DD HH:MM
    const anchor=k===0?'start':(k===2?'end':'middle');
    s+=`<text x="${X(i).toFixed(1)}" y="${H-B+18}" text-anchor="${anchor}" fill="var(--mut)" font-size="11">${esc(t)}</text>`;
  });

  const type=document.getElementById('ctype').value;
  if(type==='bar'){
    const bw=Math.max(2,(iw/n)/F*0.8);
    D.fields.forEach((f,fi)=>{
      const color=COLORS[fi%COLORS.length];
      D.values[fi].forEach((v,i)=>{
        if(v===null||v===undefined)return;
        const x=X(i)-(bw*F)/2+fi*bw, y=Y(v), h=Math.max(1,Y(lo)-y);
        s+=`<rect x="${x.toFixed(1)}" y="${y.toFixed(1)}" width="${bw.toFixed(1)}" height="${h.toFixed(1)}" fill="${color}" opacity=".85"/>`;
      });
    });
  }else{
    D.fields.forEach((f,fi)=>{
      const color=COLORS[fi%COLORS.length];
      let dpath='', pen=false;
      D.values[fi].forEach((v,i)=>{
        if(v===null||v===undefined){pen=false;return;}
        dpath+=(pen?'L':'M')+X(i).toFixed(1)+' '+Y(v).toFixed(1);
        pen=true;
      });
      if(dpath) s+=`<path d="${dpath}" fill="none" stroke="${color}" stroke-width="2" stroke-linejoin="round"/>`;
    });
  }

  // 悬停：竖线 + 提示框
  s+=`<line id="hx" x1="0" y1="${T}" x2="0" y2="${H-B}" stroke="var(--acc)" stroke-width="1" stroke-dasharray="4 3" style="display:none"/>`;
  s+=`<rect id="hit" x="${L}" y="${T}" width="${iw}" height="${ih}" fill="transparent"/>`;

  wrap.querySelector('svg')?.remove();
  const old=document.getElementById('chartMsg'); if(old) old.remove();
  wrap.insertAdjacentHTML('beforeend',
    `<svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="none">${s}</svg>`);

  // 图例（不同字段不同颜色）
  document.getElementById('legend').innerHTML=D.fields.map((f,i)=>
    `<span><i style="background:${COLORS[i%COLORS.length]}"></i>${esc(f)}</span>`).join('');

  const info=document.getElementById('chartInfo');
  const b=D.bucket_secs>=86400?(D.bucket_secs/86400)+' 天'
    :(D.bucket_secs>=3600?(D.bucket_secs/3600)+' 小时'
    :(D.bucket_secs>=60?(D.bucket_secs/60)+' 分钟':D.bucket_secs+' 秒'));
  // v0.9.2：勾选的数据列超过 8 条时只画前 8 条，必须明说画了几条、一共勾了几条，
  // 否则现场会以为"后面那几列没数据"
  const nData=dataCols().length;
  info.textContent=`颗粒度 ${b} · ${D.times.length} 个点`
    +(D.total?`（区间内 ${D.total} 条原始记录，已聚合）`:'')
    +(nData>CHART_MAX?` · 趋势图最多 ${CHART_MAX} 条线，当前只画了前 ${CHART_MAX} 条（已勾选 ${nData} 列）`:'')
    +(yView?' · 纵轴已放大（双击图表或点「复位」恢复自动范围）':'');

  const svg=wrap.querySelector('svg');
  const hit=svg.querySelector('#hit'), hx=svg.querySelector('#hx');
  // 悬停/点按：竖线 + 提示框。v0.12.0 用 pointer 事件，手机上点一下也能看值
  const showTip=ev=>{
    const box=svg.getBoundingClientRect();
    // viewBox 与 CSS 尺寸不同，按比例换算
    const vx=(ev.clientX-box.left)/box.width*W;
    let i=Math.round((vx-L)/(iw/Math.max(1,n-1)));
    i=Math.max(0,Math.min(n-1,i));
    const px=X(i);
    hx.setAttribute('x1',px);hx.setAttribute('x2',px);hx.style.display='';
    ctip.innerHTML='<b>'+esc(D.times[i]||'')+'</b>'+D.fields.map((f,k)=>
      `<div class="r"><i style="background:${COLORS[k%COLORS.length]}"></i>${esc(f)}: <b>${fmtNum(D.values[k][i],kindOf(k))}</b></div>`).join('');
    ctip.style.display='block';
    const left=px/W*box.width;
    ctip.style.left=Math.min(box.width-160,Math.max(0,left+12))+'px';
    ctip.style.top='8px';
  };
  svg.addEventListener('pointermove',showTip);
  svg.addEventListener('pointerdown',showTip);
  svg.addEventListener('pointerleave',()=>{
    ctip.style.display='none';hx.style.display='none';
  });

  // ---- 纵轴缩放（v0.12.0）----
  // 滚轮：以"光标所指的数值"为锚点缩放，锚点处的曲线不会被推走
  svg.addEventListener('wheel',ev=>{
    ev.preventDefault();
    const box=svg.getBoundingClientRect();
    const py=(ev.clientY-box.top)/box.height*H;
    const anchor=lo+(T+ih-py)/ih*(hi-lo);   // 屏幕 y → 数值
    zoomY(ev.deltaY>0?1/0.85:0.85,anchor);
  },{passive:false});
  svg.addEventListener('dblclick',yReset);
}

// 缩放纵轴：f<1 放大（跨度变小），f>1 缩小；anchor 为锚点数值（省略则按区间中点）
function zoomY(f,anchor){
  if(!yAuto)return;
  const cur=yView||yAuto;
  const span=cur.hi-cur.lo;
  if(!(span>0)||!isFinite(span))return;
  const a=(anchor===undefined||anchor===null)?(cur.lo+cur.hi)/2:anchor;
  let nl=a+(cur.lo-a)*f, nh=a+(cur.hi-a)*f;
  const autoSpan=yAuto.hi-yAuto.lo;
  // 下限：再缩就只剩一条线了；上限：缩太远图表会变成一条平线
  const minSpan=autoSpan*0.002, maxSpan=autoSpan*200;
  if(nh-nl<minSpan){const m=(nl+nh)/2;nl=m-minSpan/2;nh=m+minSpan/2;}
  if(nh-nl>maxSpan){const m=(nl+nh)/2;nl=m-maxSpan/2;nh=m+maxSpan/2;}
  if(!isFinite(nl)||!isFinite(nh))return;
  yView={lo:nl,hi:nh};
  drawChart();
}
function yReset(){yView=null;drawChart();}
// 手机上没有滚轮，用按钮凑：以区间中点为锚放大/缩小
document.getElementById('yIn').addEventListener('click',()=>zoomY(0.7));
document.getElementById('yOut').addEventListener('click',()=>zoomY(1/0.7));
document.getElementById('yRst').addEventListener('click',yReset);
// v0.9.1：只导出当前勾选的列（以前不管勾了什么，导出的都是整张表）
// v0.9.2：和查询一样必须先选时间范围（导出上限 10 万行，不给范围等于把整库拖下来）
function exportCsv(){
  const db=document.getElementById('db').value,t=document.getElementById('table').value;
  const f=document.getElementById('from').value,to=document.getElementById('to').value;
  if(!db||!t){toast('先选数据库和数据表',true);return;}
  if(!f||!to){toast('请先选择起始时间和结束时间再导出',true);return;}
  if(f>to){toast('起始时间不能晚于结束时间',true);return;}
  if(!shown.length){toast('先在「显示列」里勾选要导出的列',true);return;}
  location.href=BASE+'/api/export.csv?'+qs({limit:100000,fields:shown.join(',')});
}
// v0.10.4：离开历史页就把查询用的库连接收尾
//
// 查询每次都是"临时只读连接"，但只读连接在 WAL 模式下不会 checkpoint、也不会删 -shm，
// 页面查过的库会在 sqlite_data/ 下留一对缓存文件。这里在关页/切页/刷新时通知后端
// 做一次回收（正在归档的库后端会自动跳过，不会打断采集）。
// 用 keepalive 是因为 pagehide 之后普通 fetch 会被浏览器取消。
addEventListener('pagehide',()=>{
  try{fetch(BASE+'/api/history/close',{cache:'no-store',keepalive:true,credentials:'same-origin'});}catch(e){}
});
boot();
</script>
"##;
    shell("历史查询", base, "/history", &body, console)
}

/// 远程设备：通过 MQTT 操作**其它网关**的文件与进程
///
/// ## 为什么不是"直接在远端开个网页面"
///
/// 边缘网关九成只出不进（NAT/5G/客户网络），远端页面的端口根本连不上。
/// 所以这里让**本机网关**当操作台：浏览器只跟本机说话，跨网的那一段走 MQTT。
///
/// `mqtt` 为假时页面只显示"未启用"提示；`supervised` 只是标题上的一个字，让人知道
/// 本机保存配置后会不会自动重启（避免把"远端重启"和"本机重启"搞混）。
pub fn remote(base: &str, mqtt: bool, supervised: &str) -> String {
    let online = if mqtt {
        ""
    } else {
        r##"<div class="card"><h2>远程操作台未启用</h2>
<p class="desc">远程操作台复用网关自己的 MQTT 连接，要同时满足两条（改完重启程序）：<br>
· <b>MQTT使能 = 1</b>——没有 broker 连接什么都发不出去；<br>
· <b>远程操作台使能 = 1</b>——操作台要额外占一条连接并订阅 <b>&lt;订阅主题&gt;/+/state</b>，
纯网关形态默认关掉，不替别人收心跳。<br>
另外，被操作的那台设备要开 <b>远程管理使能 = 1</b>，否则它只发心跳、不应答任何命令（页面会显示"未开远程管理"）。</p></div>"##
    };
    let body = format!(
        r##"<div id="off">{offline}</div>
<div id="on" style="display:{shown}">
<div class="card">
  <div class="head"><h2>远程设备</h2>
    <span class="mut" id="hint">本机 ID {sup} · 主题前缀读取中…</span>
    <button class="ghost" onclick="loadDev()">刷新</button>
  </div>
  <p class="desc">下面列出在同一个 broker 上报过心跳的网关。选一台，就能像在本机一样看目录、传文件、改配置、重启。
  <b>操作前必须先在上面填对端的远程密码</b>——不填就什么都做不了（看配置、传文件、重启都会被拦下）。</p>
  <div class="bar" style="margin-bottom:10px">
    <input type="password" id="pw" value="" placeholder="连接密码（对端的 远程密码，必填）" style="flex:0 0 320px" autocomplete="off">
    <button class="ghost" onclick="ping()">测试连接</button>
    <span class="mut grow" id="pwHint">密码必填；只存在本浏览器会话里，不写进任何 config.ini</span>
  </div>
  <div class="hint" id="last" style="margin-bottom:8px">最近一次应答：—</div>
  <div class="two">
    <div>
      <div class="sel-list" id="devs"><div class="mut" style="padding:8px">正在获取设备…</div></div>
      <div class="hint" style="margin-top:8px">只显示最近上报过心跳的设备；<b>灰色</b>表示心跳已过期（可能断电/断网）。
        <b>离线的</b>可以点右边 <b>✕</b> 从本列表里删掉（报废/换机的旧记录）；在线的删了马上会回来，所以不允许。</div>
    </div>
    <div>
      <div class="bar">
        <button class="ghost" onclick="up()">↑ 上一级</button>
        <input type="text" id="path" value="" placeholder="根目录下相对路径，如 logs" style="flex:1;min-width:160px">
        <button class="ghost" onclick="ls(document.getElementById('path').value)">进入</button>
        <button class="ghost" onclick="mkdir()">新建目录</button>
        <button onclick="document.getElementById('file').click()">上传文件</button>
        <input type="file" id="file" style="display:none" onchange="upload(this)">
      </div>
      <div class="hint" id="rootLine" style="margin-bottom:6px"></div>
      <div class="hint" id="prog" style="margin-bottom:8px"></div>
      <div class="tbl-wrap">
        <table><thead><tr><th>名称</th><th>大小</th><th>修改时间</th><th style="width:230px">操作</th></tr></thead>
        <tbody id="files"><tr><td colspan="4" class="mut">先选一台设备</td></tr></tbody></table>
      </div>
      <div class="bar" id="pager" style="margin-top:8px"></div>
      <div class="bar" style="margin-top:12px">
        <button class="ghost" onclick="showCfg()">查看配置</button>
        <button class="ghost" onclick="doRestart()">重启该设备</button>
        <span class="grow"></span>
        <span class="mut" id="target"></span>
      </div>
    </div>
  </div>
</div>
<div class="card" id="cfgCard" style="display:none">
  <div class="head"><h2>远端 config.ini</h2><span class="mut" id="cfgPath"></span>
    <button class="ghost" onclick="document.getElementById('cfgCard').style.display='none'">关闭</button></div>
  <p class="desc">只读展示。要改远端配置：下载 → 本地改 → 上传覆盖 → 重启该设备。
   （直接改键值容易踩到"控制器参数"这种元组值，反而更容易写坏。）</p>
  <div class="tbl-wrap" style="max-height:44vh"><table>
    <thead><tr><th style="width:280px">键</th><th>值</th></tr></thead>
    <tbody id="cfgRows"></tbody></table></div>
</div>
</div>"##,
        offline = online,
        shown = if mqtt { "block" } else { "none" },
        sup = supervised_hint(supervised),
    );

    let body = body.replace("__BASE__", base);
    shell("远程设备", base, "/remote", &body_js(&body), mqtt)
}

/// 运行模式的一句话说明（控制台也打同一句，便于对照）
fn supervised_hint(mode: &str) -> String {
    match mode {
        "watchdog" => "（本机由看门狗托管，保存配置会自动重启）".to_string(),
        "systemd" => "（本机由 systemd 托管，保存配置会自动重启）".to_string(),
        _ => "（本机独立运行，保存配置后需手动重启）".to_string(),
    }
}

/// 把页面脚本拼到 body 后面（脚本里全是花括号，不能走 format!）
fn body_js(body: &str) -> String {
    let js = r##"
<script>
let DEV='', CUR='', CURPATH='';
// 连接密码：**必填**，只存在 sessionStorage（关掉浏览器/标签页就没了），不写回任何 config.ini。
// v0.7.8 起后端也不再拿本机配置的 `远程密码` 兜底——不输密码就是操作不了。
let PW=sessionStorage.getItem('s7gw_remote_pw')||'';
function esc(s){return String(s==null?'':s).replace(/[&<>"]/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;'}[c]));}
// 属性专用转义：连单引号一起转。远程侧的文件名/设备 ID 都不受本机控制，
// 只要把它们塞进 onclick="f('...')" 这种"属性里再套 JS 字符串"的写法，
// 一个含单引号的名字就能闭合字符串执行脚本（存储型 XSS）。所以列表一律走 data-*。
function escAttr(s){return String(s==null?'':s).replace(/[&<>"']/g,c=>({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));}
function fmtSize(n){if(n<1024)return n+' B';if(n<1048576)return (n/1024).toFixed(1)+' KB';
  if(n<1073741824)return (n/1048576).toFixed(1)+' MB';return (n/1073741824).toFixed(2)+' GB';}
async function api(url,opt){const r=await fetch(BASE+url,Object.assign({cache:'no-store'},opt||{}));
  const t=await r.text();try{return JSON.parse(t);}catch(e){throw new Error('接口返回非 JSON：'+t.slice(0,120));}}
// 一条远程命令：目标设备 + cmd + 额外字段（PW 非空时带上 auth）
//
// 成功/失败都把结果留在"最近一次应答"那一行：现场最常见的问题是
// "点了没反应，只有一闪而过的 toast"，把它钉在页面上才能截图反馈。
async function call(cmd,extra){
  // 密码必填：没填就直接拦在页面，连请求都不发（后端也会再拦一道）
  if(!PW){
    lastMsg(cmd+' 未发送：没有填远程密码',true);
    toast('请先在上面填写该设备的远程密码（对端 config.ini 的 `远程密码`）',true);
    document.getElementById('pw').focus();
    throw new Error('未填写远程密码');
  }
  const body=Object.assign({device:DEV,cmd},extra||{});
  body.password=PW;
  const t0=Date.now();
  try{
    const j=await api('/api/remote/call',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)});
    if(!j.ok) throw new Error(j.error||'远程调用失败');
    lastMsg(cmd+' 成功 '+((Date.now()-t0))+'ms',false);
    return j.data;
  }catch(e){
    lastMsg(cmd+' 失败 '+((Date.now()-t0))+'ms：'+e.message,true);
    throw e;
  }
}
function lastMsg(text,bad){
  const el=document.getElementById('last');if(!el)return;
  const t=new Date().toLocaleTimeString('zh-CN',{hour12:false});
  el.textContent='最近一次应答 '+t+' · '+text;
  el.style.color = bad ? 'var(--err)' : '';
}
// 测试连接：拿到版本/根目录/是否允许写，比"超时"三个字有用得多
async function ping(){
  if(!DEV){toast('先选一台设备',true);return;}
  spin(true);
  try{
    const d=await call('ping',{});
    toast('通！'+DEV+' · v'+(d.version||'?')+' · 根目录 '+(d.root||'?')+
      ' · 写'+(d.allow_write?'允许':'禁止')+' · 对端'+(d.auth_required?'有密码':'无密码'));
  }catch(e){toast(e.message,true);}
  spin(false);
}
function b64enc(u8){let s='';const C=0x8000;
  for(let i=0;i<u8.length;i+=C)s+=String.fromCharCode.apply(null,u8.subarray(i,i+C));
  return btoa(s);}
function b64dec(s){const bin=atob(s);const u8=new Uint8Array(bin.length);
  for(let i=0;i<bin.length;i++)u8[i]=bin.charCodeAt(i);return u8;}

async function loadDev(){
  try{
    const j=await api('/api/remote/devices');
    if(!j.ok){document.getElementById('hint').textContent=j.error;return;}
    document.getElementById('hint').textContent='本机 ID '+j.self_id+' · 主题 '+j.base+'/#';
    const box=document.getElementById('devs');
    if(!j.devices.length){box.innerHTML='<div class="mut" style="padding:8px">还没有设备上报心跳（先确认对端 MQTT使能=1 且已启动）</div>';return;}
    box.innerHTML=j.devices.map(d=>{
      const on=d.online!==false;
      const cls=(d.id===DEV)?' style="background:var(--acc2)"':'';
      // admin === false：对端只发心跳、没开 `远程管理使能`，点任何操作都会超时——先在列表里标出来
      const noAdmin=(d.admin===false)?'<span class="tag" title="对端 远程管理使能 = 0，只能看在线，不能操作">未开远程管理</span>':'';
      // v0.7.9：离线设备给一个 ✕ 从列表里删掉（心跳是 retained 报文，本机遗忘即可）
      // 设备 ID 来自 broker 上的心跳主题，不受本机控制：只进 data-*，不拼 onclick
      const del=(!on&&!d.self)?`<button class="ghost" style="padding:1px 8px;margin-left:auto"
        title="从本列表删掉这台离线设备" data-forget="${escAttr(d.id)}">✕</button>`:'';
      return `<label${cls} data-pick="${escAttr(d.id)}" data-admin="${d.admin===false?'0':'1'}">
        <span class="dot${on?' on':''}"></span><b>${esc(d.id)}</b>
        <span class="mut" style="font-size:11.5px">${esc(d.version||'')}${d.mode?' · '+esc(d.mode):''}${d.points?' · '+d.points+' 点':''} · ${on?'在线':'离线 '+d.ago+'s'}</span>
        ${noAdmin}${d.self?'<span class="tag">本机</span>':''}${del}</label>`;
    }).join('');
  }catch(e){document.getElementById('hint').textContent='设备列表获取失败：'+e.message;}
}
// 从列表里删掉一台**离线**设备（在线的不让删：心跳一秒后就会把它加回来）
async function forgetDev(id){
  if(!confirm('从本列表删掉 '+id+' ？\n\n只删本机这份设备列表（比如已报废/换机的旧记录），\n不会影响那台设备本身；它要是还活着并再发心跳，会重新出现在这里。'))return;
  try{
    const j=await api('/api/remote/forget',{method:'POST',headers:{'Content-Type':'application/json'},
      body:JSON.stringify({device:id})});
    if(!j.ok) throw new Error(j.error||'删除失败');
    if(DEV===id){DEV='';CUR='';CURPATH='';document.getElementById('target').textContent='';}
    toast('已从列表删除 '+id);
    loadDev();
  }catch(e){toast(e.message,true);}
}
function pick(id,adminOk){
  DEV=id; CUR=''; CURPATH='';
  document.getElementById('target').textContent='当前目标：'+id;
  document.getElementById('path').value='';
  if(adminOk===false){
    toast('这台设备在线，但对端 `远程管理使能 = 0`：只能看到在线状态，看配置/传文件会超时。要去对端配置里打开它并重启。',true);
  }
  if(!PW){
    // 没密码：不发送请求，直接把该做的事情说清楚
    document.getElementById('files').innerHTML='<tr><td colspan="4" class="mut">请先填写远程密码，选中的设备才会列出根目录</td></tr>';
    document.getElementById('pw').focus();
    toast('请先填写该设备的远程密码',true);
    return;
  }
  // 选中设备后**自动列根目录**（用 "/" 表示根，和手工输入斜杠等价）
  ls('/');
}
// 目录分页：一个目录条目很多时，一条 ls 应答会超过 broker 限包（常见 10240B），
// 应答根本发不出来，页面只能等到超时。所以 ls 一律带 offset，按页取。
let LS={path:'',offset:0,total:0};
async function ls(p,off){
  if(!DEV){toast('先选一台设备',true);return;}
  p=(p==null?LS.path:p); off=off||0;
  // 空路径统一按根目录处理：对端 resolve("") 与 resolve("/") 都是根，这里显式发 "/"
  if(!p) p='/';
  spin(true);
  try{
    const d=await call('ls',{path:p||'',offset:off});
    CURPATH=d.path||''; CUR=CURPATH;
    // 根目录的相对路径是空串，输入框里显式显示 "/"，免得看起来"什么都没进"
    document.getElementById('path').value=CURPATH||'/';
    LS={path:CURPATH,offset:d.offset||0,total:d.total||0};
    // 把对端的绝对根目录显示出来：读不到目录时能立刻分清是"路径不对"还是"权限不对"
    const rl=document.getElementById('rootLine');
    if(rl) rl.textContent=d.root?('对端根目录：'+d.root):'';
    const rows=(d.entries||[]).map(e=>{
      // 路径/名字只进 data-*，显示文本才走 esc()
      const ap=escAttr(e.path||''), an=escAttr(e.name||'');
      const lbl=esc(e.name||'')||'（空名）';
      const head=e.dir
        ? `<a href="javascript:void(0)" data-act="ls" data-path="${ap}">${lbl}</a>`
        : `<a href="javascript:void(0)" data-act="download" data-path="${ap}" data-name="${an}">${lbl}</a>`;
      return `<tr>
      <td>${e.dir?'📁':'📄'} ${head}</td>
      <td class="mono">${e.dir?'-':fmtSize(e.size)}</td>
      <td class="mut">${esc(e.mtime||'')}</td>
      <td>
        ${e.dir?'':`<button class="ghost" data-act="download" data-path="${ap}" data-name="${an}">下载</button>`}
        <button class="ghost" data-act="rename" data-path="${ap}">改名</button>
        <button class="ghost" data-act="del" data-path="${ap}" data-name="${an}">删除</button>
      </td></tr>`;
    }).join('');
    document.getElementById('files').innerHTML=rows||'<tr><td colspan="4" class="mut">空目录</td></tr>';
    drawPager(d);
  }catch(e){toast(e.message,true);}
  spin(false);
}
// 分页条：放在表格下方（跟历史页一致），一眼看到"共多少项、现在是第几项"
function drawPager(d){
  const box=document.getElementById('pager');
  const total=d.total||0, off=d.offset||0, n=(d.entries||[]).length;
  if(total<=n){box.innerHTML=`<span class="mut">共 ${total} 项</span>`;box.style.display='';return;}
  const pageSize=Math.max(n,1);
  const first=off+1, last=off+n;
  // 页码走 data-page，路径从 LS 取：不再把路径拼进 onclick
  box.innerHTML=
    `<button class="ghost" data-page="${Math.max(0,off-pageSize)}" ${off<=0?'disabled':''}>← 上一页</button>
     <span class="mut">共 ${total} 项 · 当前第 ${first}–${last} 项</span>
     <button class="ghost" data-page="${off+n}" ${off+n>=total?'disabled':''}>下一页 →</button>`;
  box.style.display='';
}
function up(){
  if(!CURPATH){toast('已经在根目录');return;}
  const p=CURPATH.split('/').filter(Boolean);p.pop();ls(p.join('/'));
}
async function download(path,name){
  spin(true);
  try{
    const parts=[];let off=0,size=0;
    for(let i=0;i<100000;i++){
      const d=await call('get',{path,offset:off});
      size=d.size;
      parts.push(b64dec(d.b64||''));
      off+=d.len;
      document.getElementById('prog').textContent='下载中 '+fmtSize(off)+' / '+fmtSize(size);
      if(d.eof||d.len<=0) break;
    }
    const blob=new Blob(parts,{type:'application/octet-stream'});
    const a=document.createElement('a');
    a.href=URL.createObjectURL(blob);a.download=name;a.click();
    setTimeout(()=>URL.revokeObjectURL(a.href),4000);
    document.getElementById('prog').textContent='已下载 '+fmtSize(size);
  }catch(e){toast(e.message,true);document.getElementById('prog').textContent='下载中断：'+e.message;}
  spin(false);
}
async function upload(inp){
  const f=inp.files[0];if(!f)return;
  if(!DEV){toast('先选一台设备',true);inp.value='';return;}
  const dir=document.getElementById('path').value.trim();
  const path=(dir?dir.replace(/\/+$/,'')+'/':'')+f.name;
  spin(true);
  try{
    const CH=4096; const total=f.size;
    const buf=await f.arrayBuffer();
    const u8=new Uint8Array(buf);
    for(let off=0;off<total;off+=CH){
      const seg=u8.subarray(off,Math.min(off+CH,total));
      const eof=(off+seg.length>=total);
      await call('put',{path,offset:off,b64:b64enc(seg),eof});
      document.getElementById('prog').textContent='上传中 '+fmtSize(off+seg.length)+' / '+fmtSize(total);
    }
    document.getElementById('prog').textContent='已上传 '+path+'（'+fmtSize(total)+'）';
    toast('上传完成：'+f.name);
    ls(dir);
  }catch(e){toast(e.message,true);document.getElementById('prog').textContent='上传失败：'+e.message;}
  inp.value='';spin(false);
}
async function mkdir(){
  const n=prompt('新目录名（建在当前路径下）');if(!n)return;
  const p=(CURPATH?CURPATH+'/':'')+n;
  try{await call('mkdir',{path:p});toast('已创建 '+p);ls(CURPATH);}catch(e){toast(e.message,true);}
}
async function rename(path){
  const to=prompt('新路径（相对根目录，可带目录）',path);if(!to||to===path)return;
  try{await call('mv',{from:path,to});toast('已改名');ls(CURPATH);}catch(e){toast(e.message,true);}
}
async function del(path,name){
  if(!confirm('确定删除 '+name+' ？此操作不可撤销'))return;
  try{await call('rm',{path});toast('已删除');ls(CURPATH);}catch(e){toast(e.message,true);}
}
async function showCfg(){
  if(!DEV){toast('先选一台设备',true);return;}
  spin(true);
  try{
    const d=await call('cfg',{op:'get'});
    document.getElementById('cfgCard').style.display='';
    document.getElementById('cfgPath').textContent=DEV;
    const rows=(d.entries||[]).map(e=>`<tr><td class="mono">${esc(e.key)}</td>
      <td class="mono" style="white-space:pre-wrap">${esc(e.value)}</td></tr>`).join('');
    const plcs=(d.plcs||[]).map(p=>`<tr><td class="mono">PLC</td>
      <td class="mono">${esc(p.name)} ${esc(p.ip)} (${esc(p.csv)}) ${p.enabled===false?'已停用':''}</td></tr>`).join('');
    document.getElementById('cfgRows').innerHTML=rows+plcs;
  }catch(e){toast(e.message,true);}
  spin(false);
}
async function doRestart(){
  if(!DEV){toast('先选一台设备',true);return;}
  if(!confirm('重启 '+DEV+' ？只有它由看门狗/systemd 托管才会自动回来'))return;
  try{
    await call('restart',{});
    toast('已发送重启指令');
  }catch(e){toast(e.message,true);}
}
// 密码框：必填；只存在浏览器**会话**里（关标签页即失效），留空就是不能操作
const pwEl=document.getElementById('pw');
if(pwEl){
  pwEl.value=PW;
  const savePw=()=>{
    PW=pwEl.value.trim();
    try{ PW?sessionStorage.setItem('s7gw_remote_pw',PW):sessionStorage.removeItem('s7gw_remote_pw'); }catch(e){}
    document.getElementById('pwHint').textContent=PW?'密码已填写（本次会话有效）':'密码必填；只存在本浏览器会话里，不写进任何 config.ini';
  };
  pwEl.oninput=savePw;
  // 输完密码按回车 / 离开输入框：如果已经选了设备，直接列根目录，省一次点击
  pwEl.onchange=()=>{ savePw(); if(DEV&&PW) ls('/'); };
  pwEl.onkeydown=(e)=>{ if(e.key==='Enter'){ savePw(); if(DEV&&PW) ls('/'); } };
}
// ---- 事件委托（安全修复）：列表里的路径/设备名一律从 data-* 读 ----
// 之前是 onclick="ls('${esc(path)}')"：esc 不转义单引号，对端造一个含 ' 的文件名
// 就能在本页（已登录、同源）执行任意脚本。改 data-* 后数据不再参与 JS 解析。
const filesBox=document.getElementById('files');
if(filesBox) filesBox.addEventListener('click',ev=>{
  const el=ev.target.closest('[data-act]');
  if(!el) return;
  const act=el.dataset.act, path=el.dataset.path||'', name=el.dataset.name||'';
  if(act==='ls')            ls(path);
  else if(act==='download') download(path,name);
  else if(act==='rename')   rename(path);
  else if(act==='del')      del(path,name);
});
const pagerBox=document.getElementById('pager');
if(pagerBox) pagerBox.addEventListener('click',ev=>{
  const b=ev.target.closest('[data-page]');
  if(!b||b.disabled) return;
  ls(LS.path, parseInt(b.dataset.page,10)||0);
});
const devsBox=document.getElementById('devs');
if(devsBox) devsBox.addEventListener('click',ev=>{
  // ✕ 优先：删离线设备，别把点击冒泡成"选中这台设备"
  const x=ev.target.closest('[data-forget]');
  if(x){ ev.stopPropagation(); forgetDev(x.dataset.forget||''); return; }
  const lb=ev.target.closest('[data-pick]');
  if(!lb) return;
  pick(lb.dataset.pick||'', lb.dataset.admin!=='0');
});
loadDev();
setInterval(loadDev,3000);
</script>"##;
    format!("{body}{js}")
}
