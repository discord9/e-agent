#!/usr/bin/env python3
"""聊天框上传图片用例（真实 Chromium，全部 page.route mock）：

  * upload_composer —— 可见按钮/文件选择器 + 多选/粘贴/预览移除/校验；
    纯图与无图请求形状；UserPrompt 到达后才展示且同文事件不互吞；
    带图提交原稿锁定（仅锁当前会话、等待回答不受影响、切换不串、成功清除不复活、
    失败原封不动可重试）；延迟读取期间禁发/并发上限；迟到选择拒绝；
    截断图片拒绝；混合剪贴板不吞文字；排队消费前后；会话/工作区隔离；
    图片字节不写 localStorage。
  * upload_mobile_390 —— 390px 手机视口选择/预览/移除/发送/SSE 无横向溢出。
"""
import asyncio
import base64
import json
import struct
import time
import zlib

import common

PNG_BYTES = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==")
PNG_B64 = base64.b64encode(PNG_BYTES).decode()
GIF_BYTES = base64.b64decode("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7")


def _chunk(tag, data):
    return (struct.pack(">I", len(data)) + tag + data
            + struct.pack(">I", zlib.crc32(tag + data) & 0xffffffff))


def png_header_only(width, height):
    return (b"\x89PNG\r\n\x1a\n"
            + _chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)))


def S(id_, title):
    return {"id": id_, "model": "flash", "role": "main", "status": "Idle",
            "busy": False, "active": True, "parent_session_id": None,
            "title": title, "entry_count": 0, "created_at": "2026-01-01T00:00:00Z"}


async def wait_until(pred, timeout=5.0):
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if pred():
            return True
        await asyncio.sleep(0.04)
    return False


async def push(c, event, payload):
    block = "event: %s\ndata: %s\n\n" % (event, json.dumps(payload, ensure_ascii=False))
    await c.page.evaluate(
        "b => handleSSEBlock(b, state.sessionId, state.workspace.id, sessionOpenEpoch)", block)


async def open_row(c, sid, text):
    await c.page.locator("#sidebarTree .tree-row", has_text=text).first.locator(".tree-id").click()
    await c.page.wait_for_function("id => state.sessionId === id", arg=sid)
    await c.page.wait_for_timeout(160)


async def wait_image_src(c, h):
    await c.page.wait_for_function(
        "h => [...document.querySelectorAll('#messages img.attached-image')]"
        ".some(i => (i.getAttribute('src') || '').includes('/api/images/' + h))", arg=h)


async def remove_all(c):
    while await c.page.locator(".composer-attachment-remove").count():
        await c.page.locator(".composer-attachment-remove").first.click()
        await c.page.wait_for_timeout(15)
    await c.page.wait_for_function("() => state.composerImages.length === 0")


async def choose_attachment(c, kind):
    """通过统一附件按钮（＋）的紧凑菜单选择图片/音频并打开文件选择器。"""
    async with c.page.expect_file_chooser() as chooser_info:
        await c.page.click("#attachmentBtn")
        await c.page.click('#attachmentMenu .attach-menu-item[data-kind="%s"]' % kind)
    return await chooser_info.value


async def dispatch_paste(c, image=False, text=""):
    return await c.page.evaluate("""(arg) => {
      const dt = new DataTransfer();
      if (arg.text) dt.setData("text/plain", arg.text);
      if (arg.image) {
        const bin = atob(arg.b64);
        const bytes = new Uint8Array(bin.length);
        for (let i = 0; i < bin.length; i++) bytes[i] = bin.charCodeAt(i);
        dt.items.add(new File([bytes], "shot.png", {type: "image/png"}));
      }
      let ev;
      try { ev = new ClipboardEvent("paste", {bubbles: true, cancelable: true, clipboardData: dt}); }
      catch (e) { ev = new Event("paste", {bubbles: true, cancelable: true}); }
      if (!ev.clipboardData) Object.defineProperty(ev, "clipboardData", {value: dt});
      const notCanceled = els.promptInput.dispatchEvent(ev);
      return {notCanceled, prevented: ev.defaultPrevented};
    }""", {"image": image, "text": text, "b64": PNG_B64})


async def delay_file_reads(c, on):
    if on:
        await c.ev("""() => {
          if (!window.__origArrayBuffer) window.__origArrayBuffer = File.prototype.arrayBuffer;
          window.__pendingReads = [];
          window.__delayReads = true;
          File.prototype.arrayBuffer = function() {
            const orig = window.__origArrayBuffer;
            if (!window.__delayReads) return orig.call(this);
            return new Promise((resolve, reject) => {
              window.__pendingReads.push(() => orig.call(this).then(resolve, reject));
            });
          };
        }""")
    else:
        await c.ev("""() => {
          window.__delayReads = false;
          const pending = window.__pendingReads || [];
          window.__pendingReads = [];
          for (const fn of pending) fn();
          if (window.__origArrayBuffer) File.prototype.arrayBuffer = window.__origArrayBuffer;
        }""")


async def run_upload_composer(c):
    c.sessions = [S("sess-a", "会话A"), S("sess-b", "会话B")]
    c.history = {"entries": [], "next_before_seq": None}
    c.sse_body = 'event: status\ndata: {"status":"Idle"}\n\n'

    gates = {k: {"started": asyncio.Event(), "gate": asyncio.Event(), "done": asyncio.Event()}
             for k in ("慢成功", "慢失败")}
    fail_count = {"n": 0}

    async def prompt_handler(route, url, method):
        body = route.request.post_data or ""
        c.records["prompt"].append((url, body))
        try:
            text = json.loads(body).get("text", "")
        except Exception:
            text = ""
        g = gates.get(text)
        if g is not None and not (text == "慢失败" and fail_count["n"] > 0):
            g["started"].set()
            await g["gate"].wait()
            if text == "慢失败":
                fail_count["n"] += 1
                await route.fulfill(status=500, content_type="text/plain", body="mock failure")
            else:
                await route.fulfill(status=202, content_type="application/json", body="{}")
            g["done"].set()
            return
        await route.fulfill(status=202, content_type="application/json", body="{}")

    c.extra_handlers.append((
        lambda url, method: method == "POST" and url.split("?")[0].endswith("/prompt"),
        prompt_handler,
    ))

    await c.start()
    await c.open_sidebar()
    await open_row(c, "sess-a", "会话A")
    await c.ev("stopSSE()")

    async def state_snapshot():
        return await c.page.evaluate("""() => {
          const imgs = [...document.querySelectorAll('#composerAttachments img')];
          const rm = document.querySelector('.composer-attachment-remove');
          return {
            n: state.composerImages.length,
            mimes: state.composerImages.map(x => x.mime),
            datas: state.composerImages.map(x => x.data),
            previews: imgs.length,
            srcs: imgs.map(i => i.getAttribute('src') || ''),
            natural: imgs.map(i => [i.naturalWidth, i.naturalHeight]),
            hidden: els.composerAttachments.hidden,
            input: els.promptInput.value,
            inputDisabled: els.promptInput.disabled,
            sendDisabled: els.sendBtn.disabled,
            attachmentDisabled: els.attachmentBtn.disabled,
            removeDisabled: rm ? rm.disabled : null,
            banner: els.bannerText.textContent,
            previewImgs: document.querySelectorAll('#composerAttachments img').length,
            msgUsers: document.querySelectorAll('#messages .msg-user').length,
            msgImgs: document.querySelectorAll('#messages img.attached-image').length,
          };
        }""")

    # 唯一可见附件按钮（＋）+ 紧凑类型菜单 + 文件选择器多选 + data URL 预览（实际解码）
    attrs = await c.ev("""() => {
      const b = document.getElementById('attachmentBtn'), i = document.getElementById('imageInput');
      const r = b.getBoundingClientRect();
      const visibleAttachmentLike = [...document.querySelectorAll('#chatView button')].filter(el => {
        const box = el.getBoundingClientRect();
        if (!(box.width > 0 && box.height > 0)) return false;
        const text = (el.textContent || '').trim();
        return el.id === 'attachmentBtn' || el.id === 'imageBtn' || el.id === 'audioBtn'
          || text === '＋图片' || text === '＋音频';
      });
      return {
        visible: r.width > 0 && r.height > 0,
        text: (b.textContent || '').trim(),
        label: b.getAttribute('aria-label'),
        title: b.getAttribute('title'),
        visibleIds: visibleAttachmentLike.map(el => el.id),
        legacyButtons: document.querySelectorAll('#imageBtn, #audioBtn').length,
        menuHidden: document.getElementById('attachmentMenu').hidden,
        multiple: i.multiple, accept: i.getAttribute('accept') || '',
      };
    }""")
    c.check("页面只有一个可见附件按钮且文本为 ＋",
            attrs["visible"] and attrs["text"] == "＋" and attrs["label"] == "添加附件"
            and attrs["title"] == "添加图片、音频或视频"
            and attrs["visibleIds"] == ["attachmentBtn"] and attrs["legacyButtons"] == 0,
            str(attrs))
    c.check("图片隐藏入口保留多选与 accept 白名单",
            attrs["multiple"] and "image/png" in attrs["accept"] and "image/webp" in attrs["accept"],
            str(attrs))
    # 菜单可访问 label / 图片+音频两项；Esc 与点击外部可关闭
    await c.page.click("#attachmentBtn")
    await c.page.wait_for_function(
        "() => !els.attachmentMenu.hidden && els.attachmentBtn.getAttribute('aria-expanded') === 'true'")
    menu = await c.ev("""() => {
      const m = document.getElementById('attachmentMenu');
      return {
        role: m.getAttribute('role'), label: m.getAttribute('aria-label'),
        items: [...m.querySelectorAll('.attach-menu-item')].map(x => ({
          kind: x.getAttribute('data-kind'), label: x.getAttribute('aria-label'),
          text: (x.textContent || '').trim() })),
      };
    }""")
    c.check("附件菜单有可访问 label 与图片/音频/视频三项",
            menu["role"] == "menu" and menu["label"] == "选择附件类型"
            and [i["kind"] for i in menu["items"]] == ["image", "audio", "video"]
            and [i["text"] for i in menu["items"]] == ["图片", "音频", "视频"]
            and all(i["label"] for i in menu["items"]), str(menu))
    await c.page.keyboard.press("Escape")
    await c.page.wait_for_function(
        "() => els.attachmentMenu.hidden && els.attachmentBtn.getAttribute('aria-expanded') === 'false'")
    c.check("Esc 关闭附件菜单", True, "")
    # 全局 Esc 也会收起侧边栏（既有行为）；后续 open_row 需要它保持打开。
    if not await c.ev("state.sidebar.open"):
        await c.open_sidebar()
    await c.page.click("#attachmentBtn")
    await c.page.wait_for_function("() => !els.attachmentMenu.hidden")
    await c.page.click("#promptInput")
    await c.page.wait_for_function("() => els.attachmentMenu.hidden")
    c.check("点击外部关闭附件菜单", True, "")
    chooser = await choose_attachment(c, "image")
    c.check("统一按钮 + 菜单选择图片打开多选文件选择器", chooser.is_multiple(), "")
    await chooser.set_files([{"name": "a.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.wait_for_function(
        "() => state.composerImages.length === 1 && document.querySelector('#composerAttachments img').naturalWidth === 1")
    s = await state_snapshot()
    c.check("本地选择：仅 data URL 预览且真实解码成功",
            s["previews"] == 1 and s["srcs"][0] == "data:image/png;base64," + PNG_B64
            and s["natural"][0] == [1, 1] and s["datas"][0] == PNG_B64, str(s["srcs"]))
    await remove_all(c)

    # 无图保持原 body
    await c.page.fill("#promptInput", "无图文本")
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == 1)
    c.check("无图保持原请求 {\"text\":...}", c.records["prompt"][-1][1] == '{"text":"无图文本"}',
            c.records["prompt"][-1][1])

    # 多选/移除/校验
    await c.page.set_input_files("#imageInput", [
        {"name": "a.png", "mimeType": "image/png", "buffer": PNG_BYTES},
        {"name": "b.gif", "mimeType": "image/gif", "buffer": GIF_BYTES},
    ])
    await c.page.wait_for_function("() => state.composerImages.length === 2")
    s = await state_snapshot()
    c.check("本地多选 2 张：预览/纯 base64 数据",
            s["previews"] == 2 and s["mimes"] == ["image/png", "image/gif"]
            and s["srcs"][0].startswith("data:image/png;base64,")
            and s["srcs"][1].startswith("data:image/gif;base64,"), str(s["mimes"]))
    await c.page.locator(".composer-attachment-remove").first.click()
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    c.check("预览移除按钮生效", (await state_snapshot())["mimes"] == ["image/gif"], "")
    await remove_all(c)

    await c.page.set_input_files("#imageInput", [{"name": "t.txt", "mimeType": "text/plain", "buffer": b"x"}])
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('仅支持 PNG/JPEG/WebP/GIF')")
    c.check("拒绝非图片格式", await c.ev("state.composerImages.length === 0"), "")
    five = [{"name": "n%d.png" % i, "mimeType": "image/png", "buffer": PNG_BYTES} for i in range(5)]
    await c.page.set_input_files("#imageInput", five)
    await c.page.wait_for_function("() => state.composerImages.length === 4")
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('最多添加 4 张图片')")
    c.check("最多 4 张", await c.ev("state.composerImages.length === 4"), "")
    await remove_all(c)
    await c.ev("() => addComposerImageFiles([new File([new Uint8Array(10 * 1024 * 1024 + 1)], 'big.png', {type:'image/png'})])")
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('单张图片不能超过 10 MiB')")
    c.check("单张超过 10 MiB 被拒绝", await c.ev("state.composerImages.length === 0"), "")
    await c.page.set_input_files("#imageInput", [
        {"name": "huge.png", "mimeType": "image/png", "buffer": png_header_only(5000, 4000)}])
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('图片尺寸超过限制')")
    c.check("解码前尺寸上限拒绝 16M 像素/12000 边", await c.ev("state.composerImages.length === 0"), "")
    await c.page.set_input_files("#imageInput", [
        {"name": "broken.png", "mimeType": "image/png", "buffer": png_header_only(1, 1)}])
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('图片无法解码或已损坏')")
    c.check("截断/损坏图片被实际 decode 拒绝", await c.ev("state.composerImages.length === 0"), "")
    # 总字节上限（已有小图 + 近 10MiB 的伪图，总量校验在 decode 前）
    await c.page.set_input_files("#imageInput", [{"name": "small.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    await c.page.evaluate("""(b64) => {
      const head = Uint8Array.from(atob(b64), ch => ch.charCodeAt(0));
      const tail = new Uint8Array(10 * 1024 * 1024 - 128);
      addComposerImageFiles([new File([head, tail], 'near.png', {type: 'image/png'})]);
    }""", PNG_B64)
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('图片总大小不能超过 10 MiB')")
    c.check("总原始大小超过 10 MiB 被拒绝", await c.ev("state.composerImages.length === 1"), "")
    await remove_all(c)

    # 纯图发送：UserPrompt 前无气泡；纯图空文字复用图片渲染；同文事件不互吞
    res = await dispatch_paste(c, image=True)
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    c.check("纯图粘贴被消费并生成预览", res["prevented"] is True, str(res))
    before = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before + 1)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("纯图发送 body {text:'',images:[{mime,data}]}",
            body.get("text") == "" and len(body.get("images", [])) == 1
            and body["images"][0]["mime"] == "image/png" and body["images"][0]["data"] == PNG_B64
            and "videos" not in body,
            c.records["prompt"][-1][1][:120])
    await c.page.wait_for_function("() => state.composerImages.length === 0 && els.promptInput.value === ''")
    s = await state_snapshot()
    c.check("发送成功后清空原稿且 UserPrompt 前无提前气泡",
            s["previews"] == 0 and s["hidden"] and s["msgUsers"] == 0 and s["msgImgs"] == 0, str(s))
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "",
                                 "images": [{"hash": "a" * 64, "mime": "image/png"}]})
    await wait_image_src(c, "a" * 64)
    c.check("UserPrompt 空文字带图才展示",
            await c.ev("document.querySelectorAll('#messages .msg-user').length === 1"
                       " && document.querySelectorAll('#messages img.attached-image').length === 1"), "")
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "同文"})
    await c.page.wait_for_function("() => document.querySelectorAll('#messages .msg-user').length === 2")
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "同文",
                                 "images": [{"hash": "7" * 64, "mime": "image/png"}]})
    await wait_image_src(c, "7" * 64)
    c.check("同文先纯文字后图不丢",
            await c.ev("document.querySelectorAll('#messages .msg-user').length === 3"
                       " && document.querySelectorAll('#messages img.attached-image').length === 2"
                       " && [...document.querySelectorAll('#messages .msg-user')]"
                       ".filter(n => n.getAttribute('data-user-text') === '同文').length === 2"), "")

    # 混合剪贴板不吞文字（不 preventDefault，同时加入图片）
    res = await dispatch_paste(c, image=True, text="粘贴文字")
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    c.check("混合剪贴板：文字不被 preventDefault，图片照常入列",
            res["notCanceled"] is True and res["prevented"] is False, str(res))
    await remove_all(c)

    # 慢请求：原稿锁定、可切会话/切回、成功后切回不复活
    await c.page.set_input_files("#imageInput", [{"name": "slow.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.fill("#promptInput", "慢成功")
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    before_slow = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await asyncio.wait_for(gates["慢成功"]["started"].wait(), 4)
    s = await state_snapshot()
    c.check("慢发送锁定当前会话原稿并明确提示",
            s["input"] == "慢成功" and s["previews"] == 1 and s["inputDisabled"]
            and s["sendDisabled"] and s["attachmentDisabled"] and s["removeDisabled"]
            and "图片发送中" in s["banner"], str(s))
    await c.ev("sendPrompt()")
    await c.ev("addComposerImageFiles([new File([new Uint8Array(10)], 'x.png', {type:'image/png'})])")
    await c.page.wait_for_timeout(120)
    c.check("锁定期间不能重复发送/添加",
            len([1 for _, b in c.records["prompt"] if '"慢成功"' in b]) == 1
            and await c.ev("state.composerImages.length === 1"), "")
    # 等待回答不被图片锁影响，原稿在 WaitingInput 期间保留
    await push(c, "status", {"status": "WaitingInput", "call_id": "call-img",
                             "questions": [{"id": "q", "prompt": "继续？", "free_text": True}]})
    await c.page.wait_for_function("() => state.status === 'WaitingInput'")
    s = await state_snapshot()
    c.check("等待回答输入/按钮不被图片锁禁用",
            not s["inputDisabled"] and not s["sendDisabled"] and s["banner"].find("图片发送中") >= 0, str(s))
    await push(c, "status", {"status": "Idle"})
    await c.page.wait_for_function("() => state.status === 'Idle' && els.promptInput.value === '慢成功'")
    s = await state_snapshot()
    c.check("等待结束后原稿仍锁定保留", s["inputDisabled"] and "图片发送中" in s["banner"], str(s))
    # 切到 B：其它会话不锁
    await open_row(c, "sess-b", "会话B")
    s = await state_snapshot()
    c.check("切到会话 B 不被 A 的图片提交锁住",
            not s["inputDisabled"] and not s["sendDisabled"] and not s["attachmentDisabled"]
            and s["previews"] == 0, str(s))
    await c.page.set_input_files("#imageInput", [{"name": "b.gif", "mimeType": "image/gif", "buffer": GIF_BYTES}])
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    await remove_all(c)
    # 切回 A 仍锁定保留原稿
    await open_row(c, "sess-a", "会话A")
    await c.page.wait_for_function("() => state.sessionId === 'sess-a' && els.promptInput.value === '慢成功'")
    s = await state_snapshot()
    c.check("切回会话 A 仍显示锁定的原稿与提示",
            s["inputDisabled"] and s["sendDisabled"] and s["previews"] == 1
            and "图片发送中" in s["banner"], str(s))
    # 切到 B 后 202：再切回 A 不复活
    await open_row(c, "sess-b", "会话B")
    gates["慢成功"]["gate"].set()
    await asyncio.wait_for(gates["慢成功"]["done"].wait(), 4)
    await c.page.wait_for_timeout(80)
    await open_row(c, "sess-a", "会话A")
    await c.page.wait_for_function("() => state.sessionId === 'sess-a' && state.composerImages.length === 0"
                                   " && els.promptInput.value === '' && !els.promptInput.disabled")
    s = await state_snapshot()
    c.check("成功切回 A 原稿不复活且解锁",
            s["previews"] == 0 and s["hidden"] and not s["inputDisabled"] and not s["sendDisabled"])
    # 失败中途切换再切回：原稿原封不动可重试
    await c.page.set_input_files("#imageInput", [{"name": "slowfail.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.fill("#promptInput", "慢失败")
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    await c.page.click("#sendBtn")
    await asyncio.wait_for(gates["慢失败"]["started"].wait(), 4)
    await open_row(c, "sess-b", "会话B")
    gates["慢失败"]["gate"].set()
    await asyncio.wait_for(gates["慢失败"]["done"].wait(), 4)
    await c.page.wait_for_timeout(80)
    await open_row(c, "sess-a", "会话A")
    await c.page.wait_for_function("() => state.sessionId === 'sess-a' && els.promptInput.value === '慢失败'")
    s = await state_snapshot()
    c.check("失败中途切换再切回：原稿原封不动且可编辑",
            s["input"] == "慢失败" and s["previews"] == 1
            and s["srcs"][0].startswith("data:image/png;base64,")
            and not s["inputDisabled"] and not s["sendDisabled"] and not s["attachmentDisabled"]
            and not s["removeDisabled"], str(s))
    before_retry = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before_retry + 1)
    await c.page.wait_for_function("() => state.composerImages.length === 0 && els.promptInput.value === ''")
    c.check("失败后重试成功清除原稿",
            await c.ev("document.querySelectorAll('#composerAttachments').length === 1"
                       " && els.composerAttachments.hidden === true"), "")

    # 排队：消费前无气泡、消费后只一份
    await push(c, "status", {"status": "Busy"})
    await c.page.set_input_files("#imageInput", [{"name": "queue.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.fill("#promptInput", "排队图")
    before_q = len(c.records["prompt"])
    s = await state_snapshot()
    users, imgs = s["msgUsers"], s["msgImgs"]
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before_q + 1)
    await c.page.wait_for_function("() => state.composerImages.length === 0")
    c.check("排队消费前无提前气泡/图片",
            await c.ev("document.querySelectorAll('#messages .msg-user').length") == users
            and await c.ev("document.querySelectorAll('#messages img.attached-image').length") == imgs
            and not await c.ev("els.messages.textContent.includes('排队图')"), "")
    await push(c, "PromptQueued", {"type": "prompt_queued", "text": "排队图"})
    await c.page.wait_for_function("() => !els.queueBar.hidden && els.queueBar.textContent.includes('排队图')")
    await push(c, "PromptConsumed", {"type": "prompt_consumed"})
    await c.page.wait_for_function("() => els.queueBar.hidden")
    c.check("PromptConsumed 后仍无气泡",
            await c.ev("document.querySelectorAll('#messages .msg-user').length") == users
            and not await c.ev("els.messages.textContent.includes('排队图')"), "")
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "排队图",
                                 "images": [{"hash": "e" * 64, "mime": "image/png"}]})
    await wait_image_src(c, "e" * 64)
    c.check("队列消费后只显示一份图文",
            await c.ev("document.querySelectorAll('#messages .msg-user').length") == users + 1
            and await c.ev("document.querySelectorAll('#messages img.attached-image').length") == imgs + 1, "")
    await push(c, "status", {"status": "Idle"})

    # 延迟读取：读取中禁发、并发添加不超 4 张、切换会话不串入
    await c.page.fill("#promptInput", "")
    await delay_file_reads(c, True)
    await c.page.set_input_files("#imageInput", [{"name": "d1.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.wait_for_function("() => (window.__pendingReads || []).length === 1")
    await c.page.fill("#promptInput", "读取中")
    s = await state_snapshot()
    c.check("读取中禁用发送并提示", s["sendDisabled"] and s["attachmentDisabled"]
            and "图片读取中" in s["banner"], str(s))
    before_read = len(c.records["prompt"])
    await c.page.press("#promptInput", "Enter")
    await c.page.wait_for_timeout(150)
    c.check("读取中 Enter 不发不完整内容", len(c.records["prompt"]) == before_read, "")
    await c.page.evaluate("""(b64) => {
      const bytes = Uint8Array.from(atob(b64), ch => ch.charCodeAt(0));
      const files = [0, 1, 2, 3].map(i => new File([bytes], 'c' + i + '.png', {type: 'image/png'}));
      addComposerImageFiles(files);
    }""", PNG_B64)
    await delay_file_reads(c, False)
    await c.page.wait_for_function("() => state.composerImages.length === 4")
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('最多添加 4 张图片')")
    c.check("并发添加不超过 4 张且读取结束释放限制",
            await c.ev("state.composerImages.length === 4 && !els.sendBtn.disabled"), "")
    await c.page.fill("#promptInput", "")
    await remove_all(c)
    # 延迟读取中切换会话：旧读取结果不写入 B/A
    await delay_file_reads(c, True)
    await c.page.set_input_files("#imageInput", [{"name": "late.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.wait_for_function("() => (window.__pendingReads || []).length === 1")
    await open_row(c, "sess-b", "会话B")
    await delay_file_reads(c, False)
    await c.page.wait_for_timeout(180)
    c.check("延迟读取结果不写入切换后的会话", await c.ev("state.composerImages.length === 0"), "")
    await open_row(c, "sess-a", "会话A")
    await c.page.wait_for_timeout(120)
    c.check("旧会话也不接收迟到读取", await c.ev("state.composerImages.length === 0"), "")

    # 迟到选择：文件选择器打开时绑定会话，切换后拒绝
    late_chooser = await choose_attachment(c, "image")
    await open_row(c, "sess-b", "会话B")
    await late_chooser.set_files([{"name": "latechoose.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.wait_for_timeout(180)
    c.check("迟到文件选择被拒绝", await c.ev("state.composerImages.length === 0"
                                             " && els.bannerText.textContent.includes('迟到的图片选择')"), "")
    await open_row(c, "sess-a", "会话A")

    # 会话/工作区切换不串附件；切回恢复
    await c.page.set_input_files("#imageInput", [{"name": "a-only.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.fill("#promptInput", "A草稿")
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    await open_row(c, "sess-b", "会话B")
    s = await state_snapshot()
    c.check("切到会话 B 不串附件/草稿", s["input"] == "" and s["n"] == 0 and s["hidden"], str(s))
    await c.page.set_input_files("#imageInput", [{"name": "b.gif", "mimeType": "image/gif", "buffer": GIF_BYTES}])
    await c.page.fill("#promptInput", "B草稿")
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    await open_row(c, "sess-a", "会话A")
    await c.page.wait_for_function("() => state.sessionId === 'sess-a' && state.composerImages.length === 1"
                                   " && els.promptInput.value === 'A草稿'")
    c.check("切回会话 A 恢复原草稿附件",
            (await state_snapshot())["mimes"] == ["image/png"], "")
    old_ws = await c.ev("state.workspace.id")
    await c.ev("if (typeof usageDashboardState === 'undefined') globalThis.usageDashboardState = {open: false};")
    await c.page.evaluate("""async () => {
      state.workspaces.push({id: 'ws-b', name: 'B', url: '', token: ''});
      saveWorkspaces();
      await switchWorkspace('ws-b');
    }""")
    await c.page.wait_for_function("() => state.workspace.id === 'ws-b'")
    c.check("切换工作区不串附件", await c.ev("state.composerImages.length === 0 && els.composerAttachments.hidden"), "")
    await c.page.evaluate("""async (old) => { await switchWorkspace(old); openSession('sess-a'); }""", old_ws)
    await c.page.wait_for_function("() => state.sessionId === 'sess-a' && state.composerImages.length === 1")
    c.check("切回原工作区会话恢复草稿附件",
            (await state_snapshot())["input"] == "A草稿"
            and (await state_snapshot())["mimes"] == ["image/png"], "")

    stored = await c.ev("Object.keys(localStorage).map(k => String(localStorage.getItem(k))).join('|')")
    c.check("图片字节不写 localStorage", PNG_B64 not in stored and "data:image" not in stored, "")


async def run_upload_mobile(c):
    c.sessions = [S("sess-m", "手机会话")]
    c.history = {"entries": [], "next_before_seq": None}
    c.sse_body = 'event: status\ndata: {"status":"Idle"}\n\n'
    await c.start()
    await c.open_sidebar()
    await open_row(c, "sess-m", "手机会话")
    await c.close_sidebar()
    await c.ev("stopSSE()")

    async def overflow():
        return await c.page.evaluate("""() => {
          const d = document.documentElement;
          const r = els.composerAttachments.getBoundingClientRect();
          return { page: d.scrollWidth <= window.innerWidth, strip: r.right <= window.innerWidth + 0.5 };
        }""")

    btn = await c.page.locator("#attachmentBtn").bounding_box()
    c.check("390px 统一附件按钮（＋）可见且在视口内",
            await c.page.locator("#attachmentBtn").is_visible() and btn
            and await c.ev("document.getElementById('attachmentBtn').textContent.trim() === '＋'")
            and btn["x"] >= 0 and btn["x"] + btn["width"] <= 390, str(btn))
    await c.page.click("#attachmentBtn")
    await c.page.wait_for_function("() => !els.attachmentMenu.hidden")
    menu_box = await c.page.locator("#attachmentMenu").bounding_box()
    c.check("390px 附件菜单可见且不横向溢出",
            await c.page.locator("#attachmentMenu").is_visible() and menu_box
            and menu_box["x"] >= 0 and menu_box["x"] + menu_box["width"] <= 390, str(menu_box))
    await c.page.keyboard.press("Escape")
    await c.page.wait_for_function("() => els.attachmentMenu.hidden")
    await c.page.set_input_files("#imageInput", [
        {"name": "m1.png", "mimeType": "image/png", "buffer": PNG_BYTES},
        {"name": "m2.gif", "mimeType": "image/gif", "buffer": GIF_BYTES},
    ])
    await c.page.wait_for_function("() => state.composerImages.length === 2")
    box = await c.page.locator("#composerAttachments").bounding_box()
    ov = await overflow()
    c.check("390px 预览可见且无横向溢出",
            await c.page.locator("#composerAttachments").is_visible()
            and box["x"] >= 0 and box["x"] + box["width"] <= 390.5
            and ov["page"] and ov["strip"], str({"box": box, "ov": ov}))
    await c.page.locator(".composer-attachment-remove").first.click()
    await c.page.wait_for_function("() => state.composerImages.length === 1")
    c.check("390px 预览移除可用", True, "")
    await c.page.fill("#promptInput", "手机发图")
    before = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before + 1)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("390px 发送携带图片纯 base64",
            body.get("text") == "手机发图" and len(body.get("images", [])) == 1
            and body["images"][0]["data"] == base64.b64encode(GIF_BYTES).decode(),
            c.records["prompt"][-1][1][:120])
    await c.page.wait_for_function("() => state.composerImages.length === 0")
    c.check("390px 发送后未提前展示气泡",
            await c.ev("document.querySelectorAll('#messages .msg-user').length === 0"), "")
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "手机发图",
                                 "images": [{"hash": "f" * 64, "mime": "image/png"}]})
    await wait_image_src(c, "f" * 64)
    ov = await overflow()
    c.check("390px UserPrompt 展示一份图文且无横向溢出",
            ov["page"] and await c.ev("document.querySelectorAll('#messages .msg-user').length === 1"
                                      " && document.querySelectorAll('#messages img.attached-image').length === 1"), "")


CASES = [
    {"name": "upload_composer",
     "desc": "上传图片：选择/粘贴/校验/纯图/UserPrompt/原稿锁定/切换/延迟读取/迟到选择/截断图/排队",
     "run": run_upload_composer},
    {"name": "upload_mobile_390",
     "desc": "390px 手机：图片按钮/预览/移除/发送/SSE 无横向溢出",
     "mobile": True, "viewport": {"width": 390, "height": 844},
     "run": run_upload_mobile},
]
