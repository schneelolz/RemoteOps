const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const crypto = require('node:crypto');
const net = require('node:net');
const { spawn, spawnSync } = require('node:child_process');
const { chromium } = require(process.env.REMOTEOPS_PLAYWRIGHT_MODULE || 'playwright');
const root = path.resolve(__dirname, '..');
const delay = ms => new Promise(resolve => setTimeout(resolve, ms));
async function port() {const s=net.createServer();await new Promise(r=>s.listen(0,'127.0.0.1',r));const p=s.address().port;await new Promise(r=>s.close(r));return p;}
async function waitFor(url, child) {for(let i=0;i<150;i++){if(child.exitCode!==null)throw new Error('isolated service exited');try{if((await fetch(url)).ok)return;}catch{}await delay(100);}throw new Error('isolated readiness timeout');}
async function main(){
  const work=fs.mkdtempSync(path.join(process.env.REMOTEOPS_TEST_TEMP || os.tmpdir(),'remoteops-vue-'));
  const artifacts=process.env.REMOTEOPS_UI_ARTIFACTS || path.join(root,'output/playwright/relay-vue');fs.mkdirSync(artifacts,{recursive:true});
  const [apiPort,relayPort,healthPort,frontPort]=await Promise.all([port(),port(),port(),port()]);
  const api=`http://127.0.0.1:${apiPort}`, origin=`http://127.0.0.1:${frontPort}`;
  const username='local-review',password=crypto.randomBytes(32).toString('base64url');
  const environment=Object.fromEntries(['SystemRoot','WINDIR','TEMP','TMP','USERPROFILE','APPDATA','LOCALAPPDATA','PATH'].filter(k=>process.env[k]).map(k=>[k,process.env[k]]));
  Object.assign(environment,{REMOTEOPS_RELAY_BIND:`127.0.0.1:${relayPort}`,REMOTEOPS_HEALTH_BIND:`127.0.0.1:${healthPort}`,REMOTEOPS_ADMIN_ADDR:`127.0.0.1:${apiPort}`,REMOTEOPS_TLS_CERT:path.join(work,'tls/cert.pem'),REMOTEOPS_TLS_KEY:path.join(work,'tls/key.pem'),REMOTEOPS_TLS_SANS:'localhost,127.0.0.1',REMOTEOPS_STATE_FILE:path.join(work,'relay-state.json'),REMOTEOPS_HUMAN_CONTROLLER_TOKEN:crypto.randomBytes(32).toString('base64url'),REMOTEOPS_CONTROLLER_OWNER_ID:crypto.randomUUID(),REMOTEOPS_ADMIN_USERNAME:username,REMOTEOPS_ADMIN_PASSWORD:password,REMOTEOPS_ADMIN_COOKIE_SECURE:'false'});
  const relay=spawn(process.env.REMOTEOPS_RELAY_EXECUTABLE || path.join(root,'target/debug/remoteops-relay.exe'),[],{env:environment,windowsHide:true,stdio:['ignore','pipe','pipe']});relay.stdout.resume();relay.stderr.resume();
  const frontend=spawn(process.execPath,[path.join(root,'relay-admin/node_modules/vite/bin/vite.js'),'preview','--host','127.0.0.1','--port',String(frontPort),'--strictPort'],{cwd:path.join(root,'relay-admin'),env:{...process.env,REMOTEOPS_ADMIN_API:api},windowsHide:true,stdio:['ignore','pipe','pipe']});frontend.stdout.resume();frontend.stderr.resume();
  let browser;const errors=[];let checks=0;
  try{
    await waitFor(`http://127.0.0.1:${healthPort}/health`,relay);await waitFor(origin,frontend);
    for(const url of ['/','/index.html','/app.js','/style.css']){assert.equal((await fetch(api+url)).status,404,'backend is API-only');checks++;}
    assert.equal((await fetch(origin+'/api/admin/session')).status,401);checks++;
    browser=await chromium.launch({channel:'chrome',headless:true});const page=await browser.newPage({viewport:{width:1440,height:900}});page.setDefaultTimeout(30000);
    await page.addInitScript(()=>{if(!localStorage.getItem('remoteops_relay_admin_locale'))localStorage.setItem('remoteops_relay_admin_locale','zh-CN');});
    page.on('pageerror',e=>errors.push(e.message));page.on('requestfailed',r=>console.error('request failed',new URL(r.url()).pathname,r.failure()?.errorText));page.on('request',r=>assert.equal(new URL(r.url()).origin,origin,'requests remain same-origin'));
    await page.goto(origin,{waitUntil:'domcontentloaded',timeout:60000});await page.getByLabel('管理员账号 (Username)').fill(username);await page.getByLabel('管理密码 (Password)').fill(password);await page.getByRole('button',{name:'登录管理控制台',exact:true}).click();await page.getByRole('heading',{name:'系统概览',exact:true}).waitFor();checks++;
    const go=async hash=>{await page.goto(origin+'/#/'+hash);await page.waitForTimeout(200);};
    await go('tools/settings');await page.getByRole('button',{name:'编辑说明',exact:true}).click();const guide='# 工具选择\n安全显示 <img src="https://invalid.example/leak" onerror="alert(1)">\n未验证不等于不兼容。';await page.getByLabel('全局说明',{exact:true}).fill(guide);await page.getByRole('button',{name:'保存说明',exact:true}).click();await page.locator('.tools-guide-text').waitFor();assert.equal(await page.locator('.tools-guide-text').textContent(),guide);assert.equal(await page.locator('.tools-guide img').count(),0);await page.reload();await page.locator('.tools-guide-text').waitFor();assert.equal(await page.locator('.tools-guide-text').textContent(),guide);checks+=3;
    await page.getByRole('button',{name:'编辑说明',exact:true}).click();await page.getByLabel('全局说明',{exact:true}).fill('中'.repeat(10923));await page.getByRole('button',{name:'保存说明',exact:true}).click();await page.locator('#tool-guide-error').waitFor();assert.equal((await page.getByLabel('全局说明',{exact:true}).inputValue()).length,10923);await page.getByRole('button',{name:'取消',exact:true}).click();checks++;
    // 产品级指引与 TCP 目标策略使用真实隔离后端，校验在线保存和冲突草稿保护。
    await go('global-guide');
    await page.getByLabel('RemoteOps 全局指引正文').fill('现场排查时先核对目标和权限。');
    await page.getByRole('button',{name:'保存全局指引',exact:true}).click();
    await page.getByText('已保存。新 MCP 初始化或显式刷新时会读取该版本。',{exact:true}).waitFor();
    const globalGuide=await (await page.request.get(origin+'/api/admin/global-guide')).json();
    assert.equal(globalGuide.markdown,'现场排查时先核对目标和权限。');
    const guideResponse=await page.request.get(origin+'/api/admin/global-guide');
    assert.equal(guideResponse.headers()['cache-control'],'no-store');checks+=2;
    await go('tcp-forward');
    await page.getByText('当前没有已批准目标，所有新 TCP 转发都会被拒绝。添加一条规则后保存即可批准访问。',{exact:true}).waitFor();
    await page.getByRole('button',{name:'添加目标规则',exact:true}).click();
    await page.getByLabel('目标主机或网段',{exact:true}).fill('192.0.2.10');
    await page.getByLabel('目标端口',{exact:true}).fill('80');
    await page.getByLabel('用途',{exact:true}).fill('隔离策略页面验收');
    await page.getByRole('button',{name:'保存并立即生效',exact:true}).click();
    await page.getByText('策略已生效。撤销或到期的目标转发会关闭，其余会话继续运行。',{exact:true}).waitFor();
    const tcpResponse=await page.request.get(origin+'/api/admin/tcp-forward-policy');
    assert.equal(tcpResponse.headers()['cache-control'],'no-store');
    const tcpPolicy=await tcpResponse.json();assert.equal(tcpPolicy.rules[0].host,'192.0.2.10');
    const external={...tcpPolicy,approval_contact:'隔离管理员修订了申请说明'};
    assert.equal((await page.request.put(origin+'/api/admin/tcp-forward-policy',{data:{expected_revision:tcpPolicy.revision,policy:external}})).status(),200);
    await page.getByLabel('用途',{exact:true}).fill('并发冲突保留的草稿');
    await page.getByRole('button',{name:'保存并立即生效',exact:true}).click();
    await page.getByRole('alert').filter({hasText:'tcp_policy_conflict'}).waitFor();
    assert.equal(await page.getByLabel('用途',{exact:true}).inputValue(),'并发冲突保留的草稿');checks+=5;
    await page.getByRole('button',{name:'重新读取并替换草稿',exact:true}).click();
    await page.getByLabel('用途',{exact:true}).fill('隔离策略页面验收');
    // 真实 ZIP 上传、摘要校验及目录登记，包内只有文本，不启动任何工具。
    const zip=path.join(work,'safe.zip');const result=spawnSync('python',['-c','import zipfile,sys; z=zipfile.ZipFile(sys.argv[1],"w"); z.writestr("tool.txt","isolated UI verification"); z.close()',zip],{windowsHide:true});assert.equal(result.status,0);
    await go('tools/list');await page.getByRole('button',{name:'上传 / 导入包',exact:true}).click();await page.getByLabel('ZIP 文件（最大 1 GiB）').setInputFiles(zip);await page.getByRole('button',{name:'校验并保存包',exact:true}).click();await page.getByRole('button',{name:'使用此包新增工具',exact:true}).waitFor();await page.getByRole('button',{name:'使用此包新增工具',exact:true}).click();await page.getByLabel('工具标识',{exact:true}).fill('ui-test');await page.getByLabel('工具名称',{exact:true}).fill('浏览器工具验收');await page.getByLabel('用途',{exact:true}).fill('验证工具中心独立前端布局');await page.getByLabel('使用说明',{exact:true}).fill('仅使用隔离测试包；不运行任何远程工具。');await page.getByRole('tab',{name:'版本与平台包',exact:true}).click();await page.getByRole('heading',{name:'版本 1.0.0'}).waitFor();await page.getByRole('tab',{name:'基本资料',exact:true}).click();assert.equal(await page.getByLabel('工具名称',{exact:true}).inputValue(),'浏览器工具验收');await page.getByRole('button',{name:'保存工具资料',exact:true}).click();await page.getByText('浏览器工具验收',{exact:true}).waitFor();checks+=3;
    await page.getByRole('button',{name:'编辑',exact:true}).click();await page.getByRole('tab',{name:'高级定义',exact:true}).click();const json=await page.getByLabel('版本与平台包定义（JSON）').inputValue();await page.getByLabel('版本与平台包定义（JSON）').fill('{');await page.getByRole('tab',{name:'基本资料',exact:true}).click();await page.getByRole('button',{name:'保存工具资料',exact:true}).click();await page.locator('#tool-form-error').waitFor();assert.equal(await page.getByRole('tab',{name:'高级定义',exact:true}).getAttribute('aria-selected'),'true');await page.getByLabel('版本与平台包定义（JSON）').fill(json);await page.getByRole('tab',{name:'基本资料',exact:true}).click();await page.getByLabel('工具名称',{exact:true}).fill('浏览器工具验收（已更新）');await page.getByRole('button',{name:'保存工具资料',exact:true}).click();await page.getByText('浏览器工具验收（已更新）',{exact:true}).waitFor();checks+=2;
    // 节点状态为展示夹具；实际分类由 Relay Rust 测试覆盖。
    const statuses=['synced','pending','update_pending','apply_failed','offline','upgrade_required'];
    await page.route('**/api/admin/tools',async route=>{if(route.request().method()!=='GET')return route.continue();const response=await route.fetch();const payload=await response.json();payload.data.nodes=Array.from({length:266},(_,i)=>({agent_instance_id:`test-node-${i}`,hostname:`测试节点-${String(i).padStart(3,'0')}`,supported:statuses[i%6]!=='upgrade_required',online:statuses[i%6]!=='offline',applied_revision:statuses[i%6]==='pending'?null:payload.data.revision,synced:statuses[i%6]==='synced',sync_status:statuses[i%6]}));await route.fulfill({response,json:payload});});
    await go('tools/sync');await page.locator('.tools-sync-table tbody tr').first().waitFor();assert.equal(await page.locator('.tools-sync-table tbody tr').count(),25);await page.getByRole('button',{name:'下一页',exact:true}).click();assert((await page.locator('.tools-pagination').textContent()).includes('第 2 / 11 页'));await page.getByLabel('搜索节点').fill('测试节点-265');assert.equal(await page.locator('.tools-sync-table tbody tr').count(),1);await page.getByLabel('搜索节点').fill('');await page.locator('#tools-node-filter').selectOption('apply_failed');assert((await page.locator('.tools-sync-table tbody').textContent()).includes('应用失败'));await page.locator('#tools-node-filter').selectOption('all');assert(await page.locator('.tools-sync-scroll').evaluate(el=>el.scrollHeight>el.clientHeight));checks+=5;
    // MCP 真实接入配置、一次性设置、权限、改名和撤销。
    const request=page.request;
    const put=async(url,data)=>{const r=await request.put(origin+url,{data});assert.equal(r.status(),200);return r.json();};
    await put('/api/admin/mcp/settings',{enrollment_url:'https://localhost/api/mcp/enroll',relay:`localhost:${relayPort}`,server_name:'localhost',relay_ca_pem:null,enrollment_ca_pem:null});
    await go('mcp');await page.getByRole('button',{name:'新建一次性设置',exact:true}).click();await page.getByLabel('客户端名称（可选）').fill('隔离验收 MCP');await page.getByRole('button',{name:'生成设置',exact:true}).click();await page.getByLabel('一次性设置代码',{exact:true}).waitFor();const secret=await page.getByLabel('一次性设置代码',{exact:true}).inputValue();assert(secret.length>20);await page.getByRole('button',{name:'完成并清除',exact:true}).click();assert.equal(await page.locator('#mcp-setup-code').count(),0);assert(!(await page.content()).includes(secret));checks+=2;
    const grant=await request.post(origin+'/api/admin/mcp/setups',{data:{client_name:'权限验收 MCP',expires_in_hours:1}});assert.equal(grant.status(),200);const credential=await grant.json();const enrollment=await request.post(origin+'/api/mcp/enroll',{data:{grant_id:credential.setup.grant_id,grant_secret:credential.setup.grant_secret,installation_id:crypto.randomUUID(),installation_secret:crypto.randomBytes(32).toString('base64url')}});assert.equal(enrollment.status(),200);await page.getByRole('button',{name:'刷新',exact:true}).first().click();const permission=page.getByRole('checkbox',{name:'权限验收 MCP的工具管理权限',exact:true});await permission.waitFor();assert.equal(await permission.isChecked(),false);await permission.check();await page.getByText('普通使用＋工具管理',{exact:true}).waitFor();await permission.uncheck();await page.getByText('普通使用',{exact:true}).waitFor();checks+=3;
    const clientRow=page.locator('.mcp-clients-table tbody tr').first();await clientRow.getByRole('button',{name:'修改名称',exact:true}).click();await page.getByLabel('客户端名称（可选）').fill('改名后 MCP');await page.getByRole('button',{name:'保存名称',exact:true}).click();await page.locator('.mcp-clients-table').getByText('改名后 MCP',{exact:true}).waitFor();checks++;
    // 有连接数据时验证节点选择、详情、会话操作入口；均取消，不执行远程操作。
    const agentId=crypto.randomUUID(), sessionId=crypto.randomUUID();
    const now=new Date().toISOString();
    await page.route('**/api/admin/agents',route=>route.fulfill({json:[{agent_instance_id:agentId,session_id:sessionId,hostname:'测试主机',operating_system:'Windows 11',state:'online',ready:true,connection_generation:1,supports_agent_shutdown:true,permission_mode:'approval_required',last_seen:now,lease_expires_at:new Date(Date.now()+600000).toISOString(),pairing_code_configured:true}]}));
    await page.route('**/api/admin/sessions',route=>route.fulfill({json:[{session_id:sessionId,agent_instance_id:agentId,hostname:'测试主机',state:'online',permission_mode:'approval_required',last_seen:now,controller_bindings:[{kind:'ai',controller_instance_id:crypto.randomUUID(),hostname:'测试客户端'}]}]}));
    await page.getByRole('button',{name:'刷新',exact:true}).first().click();await go('agents');await page.getByRole('checkbox',{name:'选择 测试主机',exact:true}).check();await page.getByRole('button',{name:'关闭所选（1）',exact:true}).click();await page.getByRole('dialog').waitFor();assert((await page.getByRole('dialog').textContent()).includes('不会关闭服务器'));await page.getByRole('button',{name:'取消',exact:true}).click();checks++;
    await go('sessions');await page.getByRole('button',{name:'详情',exact:true}).click();await page.getByRole('button',{name:'紧急停止',exact:true}).click();const emergency=page.getByRole('button',{name:'确认紧急停止',exact:true});assert.equal(await emergency.isDisabled(),true);await page.getByLabel('请输入大写 STOP 以确认').fill('STOP');assert.equal(await emergency.isEnabled(),true);await page.getByRole('button',{name:'取消',exact:true}).click();await page.keyboard.press('Escape');assert.equal(await page.locator('#drawer-panel').count(),0);checks+=2;
    await go('mcp');const revoked=page.locator('.mcp-clients-table tbody tr').first();await revoked.getByRole('button',{name:'撤销客户端',exact:true}).click();await page.getByRole('button',{name:'确认撤销',exact:true}).click();await page.locator('.mcp-clients-table').getByText('已撤销',{exact:true}).waitFor();checks++;
    await page.waitForFunction(()=>!document.querySelector('.toast'));
    checks += await require('./test-tools-layout-browser.cjs')(page,origin,artifacts);
    // 所有路由均使用真实 Vue 组件，明暗主题与两类视口截图。
    for(const [device,viewport] of [['desktop',{width:1440,height:900}],['mobile',{width:390,height:844}]]){
      await page.setViewportSize(viewport);
      for(const theme of ['dark','light']){
        await page.getByLabel('界面主题').selectOption(theme);
        for(const view of ['overview','sessions','agents','mcp','tools/list','tools/settings','tools/sync','global-guide','tcp-forward','identity','settings','audit']){
          await go(view);await page.screenshot({path:path.join(artifacts,`${device}-${theme}-${view.replace('/','-')}.png`),fullPage:true});assert.equal(await page.evaluate(()=>document.documentElement.scrollWidth>innerWidth),false,view+' horizontal overflow');checks++;
        }
        await go('tools/list');await page.getByRole('button',{name:'编辑',exact:true}).click();for(const tab of ['基本资料','版本与平台包','高级定义']){await page.getByRole('tab',{name:tab,exact:true}).click();await page.screenshot({path:path.join(artifacts,`${device}-${theme}-editor-${tab}.png`),fullPage:true});const footer=await page.locator('.modal-footer').boundingBox();assert(footer&&footer.y+footer.height<=viewport.height+1,'fixed footer visible');checks++;}await page.keyboard.press('Escape');assert.equal(await page.getByRole('dialog').count(),0);
      }
    }
    await go('settings');await page.getByLabel('当前密码',{exact:true}).fill(password);const changed=crypto.randomBytes(32).toString('base64url');await page.getByLabel('新密码（至少 12 字符）',{exact:true}).fill(changed);await page.getByLabel('确认新密码',{exact:true}).fill(changed);await page.getByRole('button',{name:'确认修改密码',exact:true}).click();await page.getByRole('button',{name:'登录管理控制台',exact:true}).waitFor();await page.getByLabel('管理员账号 (Username)').fill(username);await page.getByLabel('管理密码 (Password)').fill(changed);await page.getByRole('button',{name:'登录管理控制台',exact:true}).click();await page.getByRole('heading',{name:'安全设置',exact:true}).waitFor();checks++;
    await page.getByRole('button',{name:'退出',exact:true}).click();await page.getByRole('button',{name:'登录管理控制台',exact:true}).waitFor();assert(!(await page.content()).includes(secret));checks++;
    assert.deepEqual(errors,[]);fs.writeFileSync(path.join(artifacts,'verification.json'),JSON.stringify({passed:true,checks,viewports:['1440x900','2552x1274','1366x768','390x844'],themes:['dark','light'],real_backend:true,node_list_fixture:266,page_errors:errors},null,2));console.log(`PASS ${checks} browser checks; ${artifacts}`);
  }catch(error){ console.error(error.stack); if(browser){const p=browser.contexts()[0]?.pages()[0]; if(p){const alerts=await p.locator('[role=alert]').allTextContents(); console.error('UI alerts:',JSON.stringify(alerts),'JS errors:',JSON.stringify(errors)); if(await p.locator('#mcp-setup-code').count()===0)await p.screenshot({path:path.join(artifacts,'failure.png'),fullPage:true});}} throw error; }finally{if(browser)await Promise.race([browser.close(),delay(5000)]);for(const child of [frontend,relay])if(child.exitCode===null){const exited=new Promise(resolve=>child.once('exit',resolve));child.kill();await Promise.race([exited,delay(5000)]);child.stdout?.destroy();child.stderr?.destroy();}}
}
main().then(()=>process.exit(0)).catch(error=>{console.error(error.stack);process.exit(1);});
