#!/usr/bin/env python3
"""聊天框上传音频用例（真实 Chromium，全部 page.route mock；无真实 provider）。

  * audio_upload_composer —— 统一 `＋` 附件按钮 + 菜单选择音频与多选文件入口；WAV/MP3 选择后
    仅显示名字 chip（无 <audio>/data URL 回显、不回显字节）；移除；非音频/坏
    容器/单文件 >10 MiB/超过 4 个的校验；纯音频发送 POST body `audios[]`
    （`images: []`、空 text 允许）；UserPrompt 到达后才显示、音频只渲染纯文字
    提示；纯音频慢发送锁（音频发送中）、失败保留原稿/附件并可重试成功、
    混合图片+音频锁（附件发送中）；会话切换不串附件；字节不写 localStorage。
"""
import asyncio
import base64
import json
import struct
import time

import common
from .upload import S, wait_until, push, open_row, PNG_BYTES, choose_attachment

WAV_BYTES = (b"RIFF" + struct.pack("<I", 36 + 160) + b"WAVE"
             + b"fmt " + struct.pack("<IHHIIHH", 16, 1, 1, 8000, 16000, 2, 16)
             + b"data" + struct.pack("<I", 160) + b"\x00" * 160)

# Two valid MPEG-1 Layer III 128 kbps / 44.1 kHz stereo frames (417 bytes).
def _mp3_frame():
    frame = bytearray(417)
    frame[0:4] = b"\xff\xfb\x90\x00"
    return bytes(frame)


MP3_BYTES = _mp3_frame() * 2
WAV_B64 = base64.b64encode(WAV_BYTES).decode()
MP3_B64 = base64.b64encode(MP3_BYTES).decode()


async def remove_all_media(c):
    while await c.page.locator(".composer-attachment-remove").count():
        await c.page.locator(".composer-attachment-remove").first.click()
        await c.page.wait_for_timeout(15)
    await c.page.wait_for_function(
        "() => state.composerImages.length === 0 && state.composerAudios.length === 0")


async def snapshot(c):
    return await c.ev("""() => {
      const rm = document.querySelector('.composer-attachment-remove');
      return {
        auds: state.composerAudios.length,
        mimes: state.composerAudios.map(a => a.mime),
        datas: state.composerAudios.map(a => a.data),
        names: state.composerAudios.map(a => a.name),
        imgs: state.composerImages.length,
        chips: document.querySelectorAll('#composerAttachments .composer-attachment-audio').length,
        labels: [...document.querySelectorAll('#composerAttachments .composer-attachment-audio')]
          .map(e => e.textContent),
        thumbs: document.querySelectorAll('#composerAttachments img').length,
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
        msgAudioNotes: document.querySelectorAll('#messages .msg-audio-note').length,
        msgAudioText: [...document.querySelectorAll('#messages .msg-audio-note .msg-body')]
          .map(e => e.textContent),
        msgImgs: document.querySelectorAll('#messages img.attached-image').length,
      };
    }""")


async def run_audio_upload(c):
    c.sessions = [S("sess-a", "会话A"), S("sess-b", "会话B")]
    c.history = {"entries": [], "next_before_seq": None}
    c.sse_body = 'event: status\ndata: {"status":"Idle"}\n\n'

    gates = {
        k: {"started": asyncio.Event(), "gate": asyncio.Event(), "done": asyncio.Event()}
        for k in ("慢音频", "慢混合")
    }
    fail_once = {"慢音频": 1, "慢混合": 1}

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

    # 统一附件按钮（＋）+ 音频隐藏入口（accept 白名单）
    attrs = await c.ev("""() => {
      const b = document.getElementById('attachmentBtn'), i = document.getElementById('audioInput');
      const r = b.getBoundingClientRect();
      return {visible: r.width > 0 && r.height > 0, text: (b.textContent || '').trim(),
              legacyButtons: document.querySelectorAll('#imageBtn, #audioBtn').length,
              menuHidden: document.getElementById('attachmentMenu').hidden,
              multiple: i.multiple, accept: i.getAttribute('accept') || ''};
    }""")
    c.check("统一附件按钮（＋）+ 音频隐藏入口（WAV/MP3 accept 白名单）",
            attrs["visible"] and attrs["text"] == "＋" and attrs["legacyButtons"] == 0
            and attrs["menuHidden"] and attrs["multiple"]
            and "audio/wav" in attrs["accept"] and "audio/mpeg" in attrs["accept"]
            and ".wav" in attrs["accept"] and ".mp3" in attrs["accept"], str(attrs))

    chooser = await choose_attachment(c, "audio")
    c.check("统一按钮 + 菜单选择音频打开多选文件选择器", chooser.is_multiple(), "")
    await chooser.set_files([
        {"name": "clip.wav", "mimeType": "audio/wav", "buffer": WAV_BYTES},
        {"name": "song.mp3", "mimeType": "audio/mpeg", "buffer": MP3_BYTES},
    ])
    await c.page.wait_for_function("() => state.composerAudios.length === 2")
    s = await snapshot(c)
    c.check("本地选择 WAV/MP3：名字 chip、纯 base64、无 <audio>/data URL 回显",
            s["auds"] == 2 and s["mimes"] == ["audio/wav", "audio/mpeg"]
            and s["datas"] == [WAV_B64, MP3_B64]
            and s["chips"] == 2 and s["labels"] == ["clip.wav", "song.mp3"]
            and s["audioEls"] == 0 and s["thumbs"] == 0
            and "data:audio" not in s["html"] and not s["hidden"], str(s))
    await c.page.locator(".composer-attachment-remove").first.click()
    await c.page.wait_for_function("() => state.composerAudios.length === 1")
    c.check("音频移除按钮生效", (await snapshot(c))["mimes"] == ["audio/mpeg"], "")
    await remove_all_media(c)

    # 校验：非音频 / 坏容器 / 单文件上限 / 最多 4 个
    await c.page.set_input_files(
        "#audioInput", [{"name": "n.txt", "mimeType": "text/plain", "buffer": b"x"}])
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('仅支持 WAV/MP3 音频')")
    c.check("拒绝非音频文件", await c.ev("state.composerAudios.length === 0"), "")
    await c.page.set_input_files(
        "#audioInput", [{"name": "bad.wav", "mimeType": "audio/wav", "buffer": b"not audio"}])
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('仅支持 WAV/MP3 音频')")
    c.check("拒绝容器头不匹配的 WAV", await c.ev("state.composerAudios.length === 0"), "")
    await c.page.evaluate("""(b64) => {
      const head = Uint8Array.from(atob(b64), ch => ch.charCodeAt(0));
      addComposerAudioFiles([new File([head, new Uint8Array(10 * 1024 * 1024)],
        'big.wav', {type: 'audio/wav'})]);
    }""", base64.b64encode(WAV_BYTES[:12]).decode())
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('单个音频不能超过 10 MiB')")
    c.check("单文件超过 10 MiB 被拒绝", await c.ev("state.composerAudios.length === 0"), "")
    five = [{"name": "a%d.wav" % i, "mimeType": "audio/wav", "buffer": WAV_BYTES} for i in range(5)]
    await c.page.set_input_files("#audioInput", five)
    await c.page.wait_for_function("() => state.composerAudios.length === 4")
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('最多添加 4 个音频')")
    c.check("最多 4 个音频", await c.ev("state.composerAudios.length === 4"), "")
    await remove_all_media(c)

    # 纯音频发送（空 text）：POST body 带 audios[] 纯 base64；UserPrompt 前无气泡
    await c.page.set_input_files(
        "#audioInput", [{"name": "clip.wav", "mimeType": "audio/wav", "buffer": WAV_BYTES}])
    await c.page.wait_for_function("() => state.composerAudios.length === 1")
    before = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before + 1)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("纯音频发送 body：audios[] 纯 base64 + 空 text + images:[]",
            body.get("text") == "" and body.get("images") == []
            and len(body.get("audios", [])) == 1
            and body["audios"][0]["mime"] == "audio/wav"
            and body["audios"][0]["data"] == WAV_B64,
            c.records["prompt"][-1][1][:120])
    await c.page.wait_for_function("() => state.composerAudios.length === 0")
    c.check("202 后清空附件且 UserPrompt 前无提前气泡",
            await c.ev("document.querySelectorAll('#messages .msg-user').length === 0"), "")
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "",
                                 "audios": [{"hash": "a" * 64, "mime": "audio/wav",
                                             "format": "audio/wav"}]})
    await c.page.wait_for_function(
        "() => document.querySelectorAll('#messages .msg-audio-note').length === 1")
    s = await snapshot(c)
    c.check("UserPrompt 的 audios 只渲染纯文字提示（无 <audio>/<img>/字节回显）",
            s["msgAudioNotes"] == 1 and "已附带 1 个音频文件" in s["msgAudioText"][0]
            and s["msgImgs"] == 0 and s["audioEls"] == 0
            and "data:audio" not in await c.ev("els.messages.innerHTML"), str(s["msgAudioText"]))
    await push(c, "status", {"status": "Idle"})

    # 纯音频慢发送：音频发送锁 + 失败保留原稿/附件 + 重试成功
    await c.page.set_input_files(
        "#audioInput", [{"name": "retry.wav", "mimeType": "audio/wav", "buffer": WAV_BYTES}])
    await c.page.fill("#promptInput", "慢音频")
    await c.page.wait_for_function("() => state.composerAudios.length === 1")
    before = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await asyncio.wait_for(gates["慢音频"]["started"].wait(), 4)
    s = await snapshot(c)
    c.check("音频慢发送：锁当前会话原稿/附件并提示音频发送中",
            s["auds"] == 1 and s["input"] == "慢音频" and s["inputDisabled"]
            and s["sendDisabled"] and s["attachmentDisabled"]
            and s["removeDisabled"] and "音频发送中" in s["banner"], str(s))
    gates["慢音频"]["gate"].set()
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('发送失败')")
    s = await snapshot(c)
    c.check("失败后附件/原稿原封不动且可重试",
            s["auds"] == 1 and s["datas"] == [WAV_B64] and s["input"] == "慢音频"
            and not s["inputDisabled"] and not s["sendDisabled"]
            and not s["attachmentDisabled"] and not s["removeDisabled"]
            and "音频发送中" not in s["banner"], str(s))
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before + 2)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("重试成功：同一附件再次提交并清空",
            body.get("text") == "慢音频" and body["audios"][0]["data"] == WAV_B64
            and "videos" not in body, "")
    await c.page.wait_for_function(
        "() => state.composerAudios.length === 0 && els.promptInput.value === ''")
    await c.ev("setBanner('')")

    # 图片+音频混合：锁提示为「附件发送中」，失败保留两者，重试成功
    await c.page.set_input_files(
        "#imageInput", [{"name": "p.png", "mimeType": "image/png", "buffer": PNG_BYTES}])
    await c.page.set_input_files(
        "#audioInput", [{"name": "m.wav", "mimeType": "audio/wav", "buffer": WAV_BYTES}])
    await c.page.fill("#promptInput", "慢混合")
    await c.page.wait_for_function("() => state.composerImages.length === 1 && state.composerAudios.length === 1")
    before = len(c.records["prompt"])
    await c.page.click("#sendBtn")
    await asyncio.wait_for(gates["慢混合"]["started"].wait(), 4)
    s = await snapshot(c)
    c.check("混合附件慢发送锁定并提示附件发送中",
            s["auds"] == 1 and s["imgs"] == 1 and s["thumbs"] == 1 and s["chips"] == 1
            and s["inputDisabled"] and s["sendDisabled"] and "附件发送中" in s["banner"], str(s))
    gates["慢混合"]["gate"].set()
    await c.page.wait_for_function("() => els.bannerText.textContent.includes('发送失败')")
    s = await snapshot(c)
    c.check("混合失败保留图片+音频原稿",
            s["auds"] == 1 and s["imgs"] == 1 and s["input"] == "慢混合"
            and not s["sendDisabled"] and "附件发送中" not in s["banner"], str(s))
    await c.page.click("#sendBtn")
    await wait_until(lambda: len(c.records["prompt"]) == before + 2)
    body = json.loads(c.records["prompt"][-1][1])
    c.check("混合重试成功：body 同时携带 images[] 与 audios[]",
            len(body.get("images", [])) == 1
            and body["images"][0]["data"] == base64.b64encode(PNG_BYTES).decode()
            and len(body.get("audios", [])) == 1
            and body["audios"][0]["data"] == WAV_B64
            and "videos" not in body,
            c.records["prompt"][-1][1][:160])
    await c.page.wait_for_function(
        "() => state.composerImages.length === 0 && state.composerAudios.length === 0")
    await push(c, "UserPrompt", {"type": "user_prompt", "text": "慢混合",
                                 "images": [{"hash": "b" * 64, "mime": "image/png"}],
                                 "audios": [{"hash": "c" * 64, "mime": "audio/wav",
                                             "format": "audio/wav"}]})
    await c.page.wait_for_function(
        "() => document.querySelectorAll('#messages .msg-audio-note').length === 2")
    s = await snapshot(c)
    c.check("混合 UserPrompt 同时渲染图片与音频文字提示",
            s["msgImgs"] == 1 and s["msgAudioNotes"] == 2, str(s))
    await push(c, "status", {"status": "Idle"})

    # 会话隔离：附件不串会话，切回恢复；字节不写 localStorage
    await c.page.set_input_files(
        "#audioInput", [{"name": "only-a.wav", "mimeType": "audio/wav", "buffer": WAV_BYTES}])
    await c.page.wait_for_function("() => state.composerAudios.length === 1")
    await open_row(c, "sess-b", "会话B")
    c.check("切到会话 B 不串音频附件",
            await c.ev("state.composerAudios.length === 0 && els.composerAttachments.hidden"), "")
    await open_row(c, "sess-a", "会话A")
    await c.page.wait_for_function("() => state.composerAudios.length === 1")
    c.check("切回会话 A 恢复音频附件",
            (await snapshot(c))["names"] == ["only-a.wav"], "")
    c.check("音频字节不写 localStorage",
            await c.page.evaluate("""(b64) => Object.keys(localStorage).every(
                k => !String(localStorage.getItem(k) || '').includes(b64.slice(0, 32)))""",
                                  WAV_B64), "")


CASES = [
    {"name": "audio_upload_composer",
     "desc": "上传音频：WAV/MP3 选择/校验/移除/发送 audios[]/纯音频与混合锁/失败重试/提示渲染/会话隔离",
     "run": run_audio_upload},
]
