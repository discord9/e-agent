#!/usr/bin/env python3
"""聊天框上传视频用例（真实 Chromium，全部 page.route mock；无真实 provider）。

  * video_upload_composer —— 统一 `＋` 附件按钮 + 菜单新增「视频」项与原有
    图片/音频断言；只读隐藏 `#videoInput`（单文件 accept 白名单）；真实文件
    选择器上传 MP4/MOV/WebM/MKV 的四类轻量容器识别（真实容器校验由服务端做）；
    仅显示名字 chip + 明确说明（本地抽帧/声音需音频模型/不自动传完整视频），
    无 `<video>`/data URL/字节回显；移除；非视频/坏容器/跨容器族/>64 MiB/
    最多 1 个的校验；纯文字无 videos 键；视频-only 发送 POST `videos[]`；
    慢发送锁（视频发送中/混合附件发送中）、WaitingInput 保留且不吞附件、
    失败保留原稿可重试、混合图片+音频+视频发送；SSE UserPrompt 与历史 user
    的 `videos:[{hash,mime}]` 只渲染纯文字提示（无视频下载端点）；历史与 live
    ToolResult audios 同音频引用提示；多会话草稿隔离；字节不写 localStorage、
    不泄漏进 console。
"""
import asyncio
import base64
import json
import struct
import time

import common
from .upload import S, wait_until, push, open_row, PNG_BYTES, choose_attachment

MP4_BYTES = (struct.pack(">I", 24) + b"ftyp" + b"isom"
             + struct.pack(">I", 0) + b"isommp42")
MOV_BYTES = struct.pack(">I", 20) + b"ftyp" + b"qt  " + b"\x00\x00\x00\x00"
EBML_PREFIX = b"\x1a\x45\xdf\xa3\x9f\x42\x86\x81\x01\x42\xf7\x81\x01\x42\xf2\x81\x04\x42\xf3\x81\x08"
WEBM_BYTES = EBML_PREFIX + b"\x42\x82\x84webm\x42\x87\x81\x04\x42\x85\x81\x02"
MKV_BYTES = EBML_PREFIX + b"\x42\x82\x88matroska\x42\x87\x81\x04\x42\x85\x81\x02"
MP4_B64 = base64.b64encode(MP4_BYTES).decode()
VIDEO_HINT = "视频由 Agent 按需在本地抽帧，声音需音频模型，不自动传完整视频"

WAV_BYTES = (b"RIFF" + struct.pack("<I", 36 + 160) + b"WAVE"
             + b"fmt " + struct.pack("<IHHIIHH", 16, 1, 1, 8000, 16000, 2, 16)
             + b"data" + struct.pack("<I", 160) + b"\x00" * 160)
WAV_B64 = base64.b64encode(WAV_BYTES).decode()


async def remove_all_videos(c):
    while await c.page.locator(".composer-attachment-remove").count():
        # 只点视频 chip 的移除按钮，避免误删同类测试的图片/音频。
        vids = c.page.locator(".composer-attachment-video-item .composer-attachment-remove")
        if not await vids.count():
            break
        await vids.first.click()
        await c.page.wait_for_timeout(15)
    await c.page.wait_for_function("() => state.composerVideos.length === 0")


async def snapshot(c):
    return await c.ev("""() => {
      const rm = document.querySelector('.composer-attachment-remove');
      return {
        vids: state.composerVideos.length,
        vnames: state.composerVideos.map(v => v.name),
        vmimes: state.composerVideos.map(v => v.mime),
        vdatas: state.composerVideos.map(v => v.data),
        vbytes: state.composerVideos.map(v => typeof v.bytes),
        vkeys: state.composerVideos.map(v => Object.keys(v).sort()),
        imgs: state.composerImages.length,
        auds: state.composerAudios.length,
        videoChips: document.querySelectorAll('#composerAttachments .composer-attachment-video').length,
        videoNotes: [...document.querySelectorAll('#composerAttachments .composer-attachment-video-note')]
          .map(e => e.textContent),
        chips: document.querySelectorAll('#composerAttachments .composer-attachment-audio').length,
        thumbs: document.querySelectorAll('#composerAttachments img').length,
        videoEls: document.querySelectorAll('#composerAttachments video, #messages video').length,
        audioEls: document.querySelectorAll('#composerAttachments audio, #messages audio').length,
        hidden: els.composerAttachments.hidden,
        html: els.composerAttachments.innerHTML,
        input: els.promptInput.value,
        inputDisabled: els.promptInput.disabled,
        sendDisabled: els.sendBtn.disabled,
        attachmentDisabled: els.attachmentBtn.disabled,
        removeDisabled: rm ? rm.disabled : null,
        banner: els.bannerText.textContent,
        msgUsers: document.querySelectorAll('#messages .msg-user').length,
        msgImgs: document.querySelectorAll('#messages img.attached-image').length,
        msgAudioNotes: document.querySelectorAll('#messages .msg-audio-note').length,
        msgVideoNotes: document.querySelectorAll('#messages .msg-video-note').length,
        msgVideoText: [...document.querySelectorAll('#messages .msg-video-note .msg-body')]
          .map(e => e.textContent),
        toolAudioNotes: document.querySelectorAll('#messages .tool-audio-note').length,
        toolAudioText: [...document.querySelectorAll('#messages .tool-audio-note')]
          .map(e => e.textContent),
        messagesHtml: els.messages.innerHTML,
      };
    }""")


async def run_video_upload(c):
    c.sessions = [S("sess-a", "会话A"), S("sess-b", "会话B")]
    c.history = {"entries": [
        {"type": "message", "message": {"User": {"content": "历史视频", "images": [],
            "videos": [{"hash": "d" * 64, "mime": "video/mp4"}]}}},
        {"type": "message", "message": {"Assistant": {"content": None, "reasoning": None,
            "tool_calls": [{"id": "call-aud", "name": "read_audio",
                            "arguments": json.dumps({"path": "x.wav"})}]}}},
        {"type": "message", "message": {"Tool": {"call_id": "call-aud", "name": "read_audio",
            "content": "audio extracted", "images": [],
            "audios": [{"hash": "e" * 64, "mime": "audio/wav", "format": "audio/wav"}],
            "is_error": False}}},
    ], "next_before_seq": None}
    c.sse_body = 'event: status\ndata: {"status":"Idle"}\n\n'

    video_requests = []
    console_msgs = []
    c.page.on("request", lambda r: video_requests.append(r.url)
              if "/api/videos" in r.url else None)
    c.page.on("console", lambda m: console_msgs.append(m.text))

    gates = {k: {"started": asyncio.Event(), "gate": asyncio.Event(), "done": asyncio.Event()}
             for k in ("慢视频", "慢混合")}
    fail_once = {"慢视频": 1, "慢混合": 1}

    async def prompt_handler(route, url, method):
        body = route.request.post_data or ""
        c.records["prompt"].append((url, body))
        try:
            text = json.loads(body).get("text", "")
        except Exception:
            text = ""
        g = gates.get(text)
        if g is not None and not g["done"].is_set():
            g["started"].set()
            await g["gate"].wait()
            if fail_once[text] > 0:
                fail_once[text] -= 1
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

    # ---- 原菜单断言 + 新增视频入口/隐藏 input ----
    attrs = await c.ev("""() => {
      const b = document.getElementById('attachmentBtn');
      const i = document.getElementById('videoInput');
      const r = b.getBoundingClientRect();
      const vitem = document.querySelector('#attachmentMenu .attach-menu-item[data-kind="video"]');
      return {
        visible: r.width > 0 && r.height > 0,
        text: (b.textContent || '').trim(),
        label: b.getAttribute('aria-label'),
        title: b.getAttribute('title'),
        legacy: document.querySelectorAll('#imageBtn, #audioBtn').length,
        multiple: i.multiple,
        accept: i.getAttribute('accept') || '',
        videoLabel: vitem ? vitem.getAttribute('aria-label') : null,
        videoTitle: vitem ? vitem.getAttribute('title') : null,
        videoText: vitem ? (vitem.textContent || '').trim() : null,
      };
    }""")
    c.check("原菜单断言 + 视频入口：唯一 ＋ 按钮、标题与隐藏 input 白名单",
            attrs["visible"] and attrs["text"] == "＋" and attrs["label"] == "添加附件"
            and attrs["title"] == "添加图片、音频或视频" and attrs["legacy"] == 0
            and attrs["multiple"] is False
            and all(x in attrs["accept"] for x in (
                "video/mp4", "video/quicktime", "video/webm", "video/x-matroska",
                ".mp4", ".mov", ".webm", ".mkv"))
            and attrs["videoLabel"] == "添加视频" and attrs["videoText"] == "视频"
            and attrs["videoTitle"] and VIDEO_HINT in attrs["videoTitle"],
            str(attrs))
    await c.page.click("#attachmentBtn")
    await c.page.wait_for_function("() => !els.attachmentMenu.hidden")
    menu = await c.ev("""() => {
      const m = document.getElementById('attachmentMenu');
      return {
        role: m.getAttribute('role'), label: m.getAttribute('aria-label'),
        items: [...m.querySelectorAll('.attach-menu-item')].map(x => ({
          kind: x.getAttribute('data-kind'), text: (x.textContent || '').trim(),
          label: x.getAttribute('aria-label'), title: x.getAttribute('title') })),
      };
    }""")
    c.check("原菜单断言：可访问 label 与图片/音频/视频三项均保留",
            menu["role"] == "menu" and menu["label"] == "选择附件类型"
            and [i["kind"] for i in menu["items"]] == ["image", "audio", "video"]
            and [i["text"] for i in menu["items"]] == ["图片", "音频", "视频"]
            and all(i["label"] and i["title"] for i in menu["items"]), str(menu))
    await c.page.keyboard.press("Escape")
    await c.page.wait_for_function(
        "() => els.attachmentMenu.hidden && els.attachmentBtn.getAttribute('aria-expanded') === 'false'")
    if not await c.ev("state.sidebar.open"):
        await c.open_sidebar()

    # ---- 历史 user videos + 历史 ToolResult audios（只显示文字，不请求下载端点）----
    await c.page.wait_for_function(
        "() => document.querySelectorAll('#messages .msg-video-note').length === 1"
        " && document.querySelectorAll('#messages .tool-audio-note').length === 1")
    hist = await snapshot(c)
    c.check("历史 user videos 只渲染明确文案提示（无 <video>/下载端点）",
            hist["msgVideoNotes"] == 1
            and "已附带 1 个视频文件" in hist["msgVideoText"][0]
            and VIDEO_HINT in hist["msgVideoText"][0]
            and hist["videoEls"] == 0
            and "/api/videos" not in hist["messagesHtml"]
            and "data:video" not in hist["messagesHtml"],
            str(hist["msgVideoText"]))
    c.check("历史 ToolResult audios 同 audio ref 纯文字提示且卡片展开",
            hist["toolAudioNotes"] == 1
            and hist["toolAudioText"][0] == "已附带 1 个音频文件（不提供回显）"
            and hist["audioEls"] == 0
            and "data:audio" not in hist["messagesHtml"],
            str(hist["toolAudioText"]))

    # ---- 真实文件选择器选择视频：名字 chip + 说明，无播放器/data URL ----
    chooser = await choose_attachment(c, "video")
    c.check("菜单选择视频打开单选文件选择器", not chooser.is_multiple(), "")
    await chooser.set_files([{"name": "clip.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    s = await snapshot(c)
    c.check("视频本地选择：名字 chip + 明确文案 + 纯 base64（无 <video>/data URL）",
            s["vids"] == 1 and s["vnames"] == ["clip.mp4"] and s["vmimes"] == ["video/mp4"]
            and s["vdatas"] == [MP4_B64] and s["vbytes"] == ["number"]
            and s["videoChips"] == 1 and s["videoNotes"] == [VIDEO_HINT]
            and s["videoEls"] == 0 and s["audioEls"] == 0 and s["thumbs"] == 0
            and "data:video" not in s["html"] and not s["hidden"]
            and s["vkeys"] == [["bytes", "data", "mime", "name"]],
            str(s))
    await c.page.locator(".composer-attachment-video-item .composer-attachment-remove").click()
    await c.page.wait_for_function(
        "() => state.composerVideos.length === 0 && els.composerAttachments.hidden")
    c.check("视频移除按钮生效并隐藏附件区",
            await c.ev("document.querySelectorAll('#composerAttachments .composer-attachment-video').length === 0"),
            "")

    # ---- 校验：非视频 / 坏容器 / 跨容器族 / >64 MiB / 最多 1 个 ----
    await c.page.set_input_files(
        "#videoInput", [{"name": "n.txt", "mimeType": "text/plain", "buffer": b"x"}])
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('仅支持 MP4/MOV/WebM/MKV 视频')")
    c.check("拒绝非视频格式", await c.ev("state.composerVideos.length === 0"), "")
    await c.ev("setBanner('')")
    await c.page.set_input_files(
        "#videoInput", [{"name": "bad.mp4", "mimeType": "video/mp4", "buffer": b"not a video file"}])
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('仅支持 MP4/MOV/WebM/MKV 视频')")
    c.check("拒绝容器头不匹配的视频", await c.ev("state.composerVideos.length === 0"), "")
    await c.ev("setBanner('')")
    await c.page.set_input_files(
        "#videoInput", [{"name": "fake.mp4", "mimeType": "video/mp4", "buffer": WEBM_BYTES}])
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('仅支持 MP4/MOV/WebM/MKV 视频')")
    c.check("拒绝 MIME 与容器族不符（MP4 声明 + WebM 字节）",
            await c.ev("state.composerVideos.length === 0"), "")
    await c.ev("setBanner('')")
    await c.page.evaluate("""() => addComposerVideoFiles([
      { name: 'big.mp4', type: 'video/mp4', size: 64 * 1024 * 1024 + 1 }])""")
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('单个视频不能超过 64 MiB')")
    c.check("单个视频超过 64 MiB 被拒绝", await c.ev("state.composerVideos.length === 0"), "")
    await c.ev("setBanner('')")

    for name, mime, buf, expect in [
        ("clip.mov", "video/quicktime", MOV_BYTES, "video/quicktime"),
        ("clip.webm", "video/webm", WEBM_BYTES, "video/webm"),
        ("clip.mkv", "video/x-matroska", MKV_BYTES, "video/x-matroska"),
        ("clip.mp4", "video/mp4", MP4_BYTES, "video/mp4"),
    ]:
        await c.page.set_input_files(
            "#videoInput", [{"name": name, "mimeType": mime, "buffer": buf}])
        await c.page.wait_for_function("m => state.composerVideos.length === 1 && state.composerVideos[0].mime === m",
                                      arg=expect)
        await remove_all_videos(c)

    await c.page.set_input_files(
        "#videoInput", [{"name": "one.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    await c.page.evaluate("""(b64) => {
      const bytes = Uint8Array.from(atob(b64), ch => ch.charCodeAt(0));
      addComposerVideoFiles([new File([bytes], 'two.mp4', {type: 'video/mp4'})]);
    }""", MP4_B64)
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('最多添加 1 个视频')")
    c.check("最多添加 1 个视频", await c.ev("state.composerVideos.length === 1"), "")
    await remove_all_videos(c)
    await c.ev("setBanner('')")

    # ---- 无视频保持原请求；视频-only 发送 videos[] ----
    await c.page.fill("#promptInput", "纯文字")
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == 1)
    c.check("无视频保持原请求且省略 videos 键",
            c.records["prompt"][-1][1] == '{"text":"纯文字"}', c.records["prompt"][-1][1])

    await c.page.set_input_files(
        "#videoInput", [{"name": "only.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.fill("#promptInput", "")
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == 2)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("视频-only 发送：空 text + 纯 base64 videos[{mime,data}]",
            body.get("text") == "" and body.get("videos") == [
                {"mime": "video/mp4", "data": MP4_B64}],
            c.records["prompt"][-1][1][:160])
    await c.page.wait_for_function(
        "() => state.composerVideos.length === 0 && els.promptInput.value === ''"
        " && els.composerAttachments.hidden")
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "",
                                 "videos": [{"hash": "a" * 64, "mime": "video/mp4"}]})
    await c.page.wait_for_function(
        "() => document.querySelectorAll('#messages .msg-video-note').length === 2")
    s = await snapshot(c)
    c.check("live UserPrompt videos 只渲染纯文字提示（无 <video>/下载端点）",
            s["msgVideoNotes"] == 2 and s["msgVideoText"][-1].endswith(VIDEO_HINT)
            and s["videoEls"] == 0 and "data:video" not in s["messagesHtml"]
            and "/api/videos" not in s["messagesHtml"], str(s["msgVideoText"]))
    await push(c, "status", {"status": "Idle"})

    # ---- 慢视频发送：视频发送中锁、WaitingInput 保留、切会话、失败原样重试 ----
    await c.page.set_input_files(
        "#videoInput", [{"name": "slow.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.fill("#promptInput", "慢视频")
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    before = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await asyncio.wait_for(gates["慢视频"]["started"].wait(), 4)
    s = await snapshot(c)
    c.check("视频慢发送锁定当前会话并提示视频发送中",
            s["vids"] == 1 and s["input"] == "慢视频" and s["inputDisabled"]
            and s["sendDisabled"] and s["attachmentDisabled"] and s["removeDisabled"]
            and "视频发送中" in s["banner"], str(s))
    await c.ev("sendPrompt()")
    await c.page.evaluate("""(b64) => {
      const bytes = Uint8Array.from(atob(b64), ch => ch.charCodeAt(0));
      addComposerVideoFiles([new File([bytes], 'locked.mp4', {type: 'video/mp4'})]);
    }""", MP4_B64)
    await c.page.wait_for_timeout(120)
    c.check("锁定期间不能重复发送/添加视频",
            len([1 for _, b in c.records["prompt"] if '"慢视频"' in b]) == 1
            and await c.ev("state.composerVideos.length === 1"))
    await push(c, "status", {"status": "WaitingInput", "call_id": "call-v",
                             "questions": [{"id": "q", "prompt": "继续？", "free_text": True}]})
    await c.page.wait_for_function("() => state.status === 'WaitingInput'")
    s = await snapshot(c)
    c.check("等待回答保留视频附件且输入/按钮不被视频锁禁用",
            s["vids"] == 1 and s["videoChips"] == 1
            and not s["inputDisabled"] and not s["sendDisabled"]
            and "视频发送中" in s["banner"], str(s))
    await push(c, "status", {"status": "Idle"})
    await c.page.wait_for_function("() => state.status === 'Idle' && els.promptInput.value === '慢视频'")
    s = await snapshot(c)
    c.check("等待结束后原稿与视频仍锁定保留",
            s["inputDisabled"] and s["vids"] == 1 and "视频发送中" in s["banner"], str(s))
    await open_row(c, "sess-b", "会话B")
    s = await snapshot(c)
    c.check("切到会话 B 不串视频附件且不被 A 的锁影响",
            s["vids"] == 0 and s["hidden"] and not s["inputDisabled"]
            and not s["sendDisabled"] and not s["attachmentDisabled"], str(s))
    await open_row(c, "sess-a", "会话A")
    await c.page.wait_for_function("() => state.sessionId === 'sess-a'")
    s = await snapshot(c)
    c.check("切回会话 A 恢复锁定中的视频原稿",
            s["vids"] == 1 and s["inputDisabled"] and "视频发送中" in s["banner"], str(s))
    gates["慢视频"]["gate"].set()
    await asyncio.wait_for(gates["慢视频"]["done"].wait(), 4)
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('发送失败')")
    s = await snapshot(c)
    c.check("视频发送失败保留原稿/附件可重试",
            s["vids"] == 1 and s["vdatas"] == [MP4_B64] and s["input"] == "慢视频"
            and not s["inputDisabled"] and not s["sendDisabled"]
            and not s["attachmentDisabled"] and not s["removeDisabled"]
            and "视频发送中" not in s["banner"], str(s))
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before + 2)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("视频重试成功：同一附件再次提交并清空",
            body.get("text") == "慢视频"
            and body.get("videos") == [{"mime": "video/mp4", "data": MP4_B64}]
            and body.get("images") == [] and body.get("audios") == [],
            c.records["prompt"][-1][1][:160])
    await c.page.wait_for_function(
        "() => state.composerVideos.length === 0 && els.promptInput.value === ''")
    await c.ev("setBanner('')")

    # ---- WaitingInput 回答：不携带附件、不吞视频 ----
    await c.page.set_input_files(
        "#videoInput", [{"name": "wait.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    await push(c, "status", {"status": "WaitingInput", "call_id": "call-v2",
                             "questions": [{"id": "q2", "prompt": "回答？", "free_text": True}]})
    await c.page.wait_for_function("() => state.status === 'WaitingInput'")
    before_wait = len(c.records["prompt"])
    await c.page.fill("#promptInput", "等待回答")
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before_wait + 1)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("等待回答只提交 call_id+text，不携带/不吞视频",
            body == {"text": "等待回答", "call_id": "call-v2"}
            and await c.ev("state.composerVideos.length === 1"), c.records["prompt"][-1][1])
    await push(c, "status", {"status": "Idle"})
    await c.page.wait_for_function("() => state.status === 'Idle'")
    c.check("等待回答结束后视频附件仍在 composer",
            await c.ev("state.composerVideos.length === 1"), "")
    await remove_all_videos(c)
    await c.page.fill("#promptInput", "")
    await c.ev("setBanner('')")

    # ---- 图片+音频+视频混合：附件发送中锁、失败保留、重试成功、UserPrompt 混合提示 ----
    await c.page.set_input_files(
        "#imageInput", [{"name": "p.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.set_input_files(
        "#audioInput", [{"name": "m.wav", "mimeType": "audio/wav", "buffer": WAV_BYTES}])
    await c.page.set_input_files(
        "#videoInput", [{"name": "mix.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.fill("#promptInput", "慢混合")
    await c.page.wait_for_function(
        "() => state.composerImages.length === 1 && state.composerAudios.length === 1"
        " && state.composerVideos.length === 1")
    before_mix = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await asyncio.wait_for(gates["慢混合"]["started"].wait(), 4)
    s = await snapshot(c)
    c.check("混合附件慢发送锁定并提示附件发送中",
            s["imgs"] == 1 and s["auds"] == 1 and s["vids"] == 1
            and s["thumbs"] == 1 and s["chips"] == 1 and s["videoChips"] == 1
            and s["inputDisabled"] and s["sendDisabled"] and "附件发送中" in s["banner"], str(s))
    gates["慢混合"]["gate"].set()
    await asyncio.wait_for(gates["慢混合"]["done"].wait(), 4)
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('发送失败')")
    s = await snapshot(c)
    c.check("混合失败保留图片+音频+视频原稿",
            s["imgs"] == 1 and s["auds"] == 1 and s["vids"] == 1 and s["input"] == "慢混合"
            and not s["sendDisabled"] and "附件发送中" not in s["banner"], str(s))
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before_mix + 2)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("混合重试成功：body 同时携带 images[]/audios[]/videos[]",
            body.get("text") == "慢混合"
            and len(body.get("images", [])) == 1
            and body["images"][0]["data"] == base64.b64encode(PNG_BYTES).decode()
            and len(body.get("audios", [])) == 1 and body["audios"][0]["data"] == WAV_B64
            and body.get("videos") == [{"mime": "video/mp4", "data": MP4_B64}],
            c.records["prompt"][-1][1][:200])
    await c.page.wait_for_function(
        "() => state.composerImages.length === 0 && state.composerAudios.length === 0"
        " && state.composerVideos.length === 0")
    pre_mix = await snapshot(c)
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "慢混合",
                                 "images": [{"hash": "b" * 64, "mime": "image/png"}],
                                 "audios": [{"hash": "c" * 64, "mime": "audio/wav",
                                             "format": "audio/wav"}],
                                 "videos": [{"hash": "a" * 64, "mime": "video/mp4"}]})
    await c.page.wait_for_function(
        "n => document.querySelectorAll('#messages .msg-video-note').length === n",
        arg=pre_mix["msgVideoNotes"] + 1)
    s = await snapshot(c)
    c.check("混合 UserPrompt 同时渲染图片 + 音频文字提示 + 视频文字提示",
            s["msgImgs"] == pre_mix["msgImgs"] + 1
            and s["msgAudioNotes"] == pre_mix["msgAudioNotes"] + 1
            and s["msgVideoNotes"] == pre_mix["msgVideoNotes"] + 1
            and s["videoEls"] == 0 and s["audioEls"] == 0, str(s))

    # ---- live ToolResult audios 提示 ----
    before_tool_audio = s["toolAudioNotes"]
    await push(c, "ToolCall", {"type": "tool_call", "name": "read_audio",
                               "arguments": "{}", "call_id": "live-aud"})
    await push(c, "ToolResult", {"type": "tool_result", "is_error": False,
                                 "content": "live audio shown", "call_id": "live-aud",
                                 "audios": [{"hash": "f" * 64, "mime": "audio/wav",
                                             "format": "audio/wav"}]})
    await c.page.wait_for_function(
        "n => document.querySelectorAll('#messages .tool-audio-note').length === n",
        arg=before_tool_audio + 1)
    s = await snapshot(c)
    c.check("live ToolResult audios 渲染同款 audio ref 纯文字提示",
            s["toolAudioNotes"] == before_tool_audio + 1
            and s["toolAudioText"][-1] == "已附带 1 个音频文件（不提供回显）"
            and s["audioEls"] == 0, str(s["toolAudioText"]))
    await push(c, "status", {"status": "Idle"})

    # ---- 附件 body 构造/序列化抛错：统一失败清理解锁、保留附件/原稿、可重试 ----
    await c.page.set_input_files(
        "#videoInput", [{"name": "boom.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.fill("#promptInput", "构造抛错")
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    before_boom = len(c.records["prompt"])
    await c.ev("""() => {
      const v = state.composerVideos[0];
      Object.defineProperty(v, 'data', { configurable: true, enumerable: true,
        get() { throw new Error('boom data'); } });
    }""")
    await c.page.click("#sendBtn")
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('boom data')")
    err_state = await c.ev("""() => ({
      vids: state.composerVideos.length,
      name: state.composerVideos[0] && state.composerVideos[0].name,
      input: els.promptInput.value,
      inputDisabled: els.promptInput.disabled,
      sendDisabled: els.sendBtn.disabled,
      attachmentDisabled: els.attachmentBtn.disabled,
      locked: !!currentImageLock(),
      banner: els.bannerText.textContent,
    })""")
    c.check("附件 body 构造抛错：统一失败清理解锁并保留原稿/附件",
            err_state["vids"] == 1 and err_state["name"] == "boom.mp4"
            and err_state["input"] == "构造抛错"
            and not err_state["inputDisabled"] and not err_state["sendDisabled"]
            and not err_state["attachmentDisabled"] and not err_state["locked"]
            and "发送失败" in err_state["banner"]
            and len(c.records["prompt"]) == before_boom,
            str(err_state))
    await c.page.evaluate("""(b64) => {
      const v = state.composerVideos[0];
      Object.defineProperty(v, 'data', { configurable: true, enumerable: true, writable: true, value: b64 });
      renderComposerImages();
    }""", MP4_B64)
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before_boom + 1)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("构造抛错修复后可重试成功并清空",
            body.get("text") == "构造抛错"
            and body.get("videos") == [{"mime": "video/mp4", "data": MP4_B64}],
            c.records["prompt"][-1][1][:160])
    await c.page.wait_for_function(
        "() => state.composerVideos.length === 0 && els.promptInput.value === ''")
    await c.ev("setBanner('')")

    await c.page.set_input_files(
        "#videoInput", [{"name": "boom2.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.fill("#promptInput", "序列化抛错")
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    before_boom2 = len(c.records["prompt"])
    await c.ev("""() => {
      if (!window.__origStringify) window.__origStringify = JSON.stringify;
      window.__throwStringifyOnce = true;
      JSON.stringify = function(v) {
        if (window.__throwStringifyOnce) {
          window.__throwStringifyOnce = false;
          throw new Error('boom stringify');
        }
        return window.__origStringify(v);
      };
    }""")
    await c.page.click("#sendBtn")
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('boom stringify')")
    s = await snapshot(c)
    c.check("JSON.stringify 抛错：统一失败清理解锁并保留附件/原稿",
            s["vids"] == 1 and s["vnames"] == ["boom2.mp4"]
            and s["vdatas"] == [MP4_B64] and s["input"] == "序列化抛错"
            and not s["inputDisabled"] and not s["sendDisabled"]
            and not s["attachmentDisabled"] and not s["removeDisabled"]
            and "发送失败" in s["banner"]
            and await c.ev("!currentImageLock()")
            and len(c.records["prompt"]) == before_boom2,
            str(s))
    await c.ev("""() => {
      if (window.__origStringify) {
        JSON.stringify = window.__origStringify;
        delete window.__origStringify;
      }
      window.__throwStringifyOnce = false;
    }""")
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before_boom2 + 1)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("序列化抛错后重试成功并清空",
            body.get("text") == "序列化抛错"
            and body.get("videos") == [{"mime": "video/mp4", "data": MP4_B64}],
            c.records["prompt"][-1][1][:160])
    await c.page.wait_for_function(
        "() => state.composerVideos.length === 0 && els.promptInput.value === ''")
    await c.ev("setBanner('')")

    # ---- 会话隔离 + 字节不写 localStorage / 不泄漏进 console ----
    await c.page.set_input_files(
        "#videoInput", [{"name": "only-a.mp4", "mimeType": "video/mp4", "buffer": MP4_BYTES}])
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    await open_row(c, "sess-b", "会话B")
    c.check("切到会话 B 不串视频附件",
            await c.ev("state.composerVideos.length === 0 && els.composerAttachments.hidden"), "")
    await open_row(c, "sess-a", "会话A")
    await c.page.wait_for_function("() => state.composerVideos.length === 1")
    c.check("切回会话 A 恢复视频附件",
            (await snapshot(c))["vnames"] == ["only-a.mp4"], "")
    c.check("视频字节不写 localStorage",
            await c.page.evaluate("""(b64) => Object.keys(localStorage).every(
                k => !String(localStorage.getItem(k) || '').includes(b64.slice(0, 32)))""",
                                  MP4_B64), "")
    c.check("视频字节不泄漏进 console 日志",
            all(MP4_B64[:32] not in m for m in console_msgs),
            "; ".join(m for m in console_msgs if MP4_B64[:32] in m)[:160])
    c.check("页面从不请求视频下载端点", not video_requests, str(video_requests[:3]))


CASES = [
    {"name": "video_upload_composer",
     "desc": "上传视频：＋菜单视频项/选择/移除/校验/视频-only 与混合发送/锁/WaitingInput/失败重试/live与历史 video+tool audios 提示/隔离",
     "run": run_video_upload},
]
