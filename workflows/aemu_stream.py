import asyncio
import base64
import fractions
import io
import json
import os
import platform
import shutil
import subprocess
import sys
import threading
import time

try:
    import av
    from aiortc import RTCConfiguration, RTCIceServer, RTCPeerConnection, RTCSessionDescription
    from aiortc.mediastreams import MediaStreamTrack
except Exception:
    RTCPeerConnection = None
    MediaStreamTrack = object

try:
    from PIL import Image
except Exception:
    Image = None

OUT = os.environ.get("AEMU_OUT", ".")
KIND = os.environ.get("AEMU_KIND", "desktop")
SYSTEM = platform.system()
LIMIT = 45 * 60
RATES = {360: 700, 480: 1200, 720: 2500, 1080: 5000}


def number(name, default, low, high):
    digits = "".join(c for c in os.environ.get(name, "") if c.isdigit())
    value = int(digits) if digits else default
    return max(low, min(high, value))


MINUTES = number("AEMU_MINUTES", 1, 1, 30)
FPS = number("AEMU_FPS", 10, 1, 20)
HEIGHT = min(RATES, key=lambda size: abs(size - number("AEMU_QUALITY", 720, 240, 1080)))
KEEP = number("AEMU_KEEP_S", 5, 0, 300)
RECORD = number("AEMU_RECORD", 0, 0, 1) == 1
TOP_RATE = int(RATES[HEIGHT] * 1000 * (0.5 + 0.5 * FPS / 20))

state = {"channel": None, "stop": False, "first": 0.0, "size": None, "notes": set(), "loop": None, "sent": 0, "booted": False}
latest = {"image": None, "frame": None, "at": 0.0}
lock = threading.Lock()


def run(args, wait=20):
    return subprocess.run(args, capture_output=True, timeout=wait)


def adb():
    found = shutil.which("adb")
    if found:
        return found
    for name in ("ANDROID_HOME", "ANDROID_SDK_ROOT"):
        root = os.environ.get(name, "")
        path = os.path.join(root, "platform-tools", "adb")
        if root and os.path.exists(path):
            return path
    return "adb"


def udid():
    given = os.environ.get("AEMU_UDID", "")
    if given:
        return given
    try:
        with open(os.path.join(OUT, "udid.txt")) as file:
            return file.read().strip()
    except Exception:
        return ""


def fit(width, height):
    scale = min(1.0, HEIGHT / min(width, height))
    return max(2, int(width * scale) // 2 * 2), max(2, int(height * scale) // 2 * 2)


def put(image=None, frame=None, full=None):
    with lock:
        if full:
            state["size"] = full
        latest["image"] = image
        latest["frame"] = frame
        latest["at"] = time.time()
        if not state["first"]:
            state["first"] = time.time()


def shot_bytes():
    path = os.path.join(OUT, "frame.jpg")
    if KIND == "apple":
        device = udid()
        if not device:
            return None
        done = run(["xcrun", "simctl", "io", device, "screenshot", "--type=jpeg", path])
        return open(path, "rb").read() if done.returncode == 0 else None
    if KIND == "android":
        done = run([adb(), "exec-out", "screencap", "-p"])
        return done.stdout if done.returncode == 0 and done.stdout[:4] == b"\x89PNG" else None
    if SYSTEM == "Darwin":
        done = run(["screencapture", "-x", "-t", "jpg", path])
        return open(path, "rb").read() if done.returncode == 0 else None
    if SYSTEM == "Linux":
        done = run(["import", "-display", os.environ.get("DISPLAY", ":99"), "-window", "root", path])
        return open(path, "rb").read() if done.returncode == 0 else None
    return None


def shots():
    while not state["stop"]:
        began = time.time()
        try:
            raw = shot_bytes()
            if raw:
                picture = Image.open(io.BytesIO(raw)).convert("RGB")
                full = picture.size
                put(image=picture.resize(fit(*full)), full=full)
        except Exception:
            pass
        time.sleep(max(0.02, 1.0 / FPS - (time.time() - began)))


def screen():
    try:
        import mss

        with (mss.MSS() if hasattr(mss, "MSS") else mss.mss()) as grabber:
            area = grabber.monitors[1] if len(grabber.monitors) > 1 else grabber.monitors[0]
            probe = grabber.grab(area)
            if SYSTEM == "Darwin" and not any(probe.rgb[::997]):
                raise RuntimeError("blank")
            while not state["stop"]:
                began = time.time()
                grabbed = grabber.grab(area)
                picture = Image.frombytes("RGB", grabbed.size, grabbed.bgra, "raw", "BGRX")
                put(image=picture.resize(fit(*grabbed.size)), full=(area["width"], area["height"]))
                time.sleep(max(0.005, 1.0 / FPS - (time.time() - began)))
    except Exception as error:
        print("Fast screen capture is not available (%s). Using screenshots." % error, flush=True)
        shots()


def android():
    while not state["stop"] and not state["booted"]:
        try:
            ready = run([adb(), "shell", "getprop", "sys.boot_completed"])
            if ready.returncode == 0 and ready.stdout.strip() == b"1":
                state["booted"] = True
                break
        except Exception:
            pass
        time.sleep(2)
    try:
        found = run([adb(), "shell", "wm", "size"]).stdout.decode("utf-8", "replace")
        parts = found.strip().split()[-1].split("x")
        full = (int(parts[0]), int(parts[1]))
    except Exception:
        full = None
    failures = 0
    while not state["stop"] and full and failures < 2:
        width, height = fit(*full)
        got = 0
        process = None
        try:
            process = subprocess.Popen(
                [adb(), "exec-out", "screenrecord", "--output-format=h264", "--size", "%dx%d" % (width, height), "--bit-rate", str(TOP_RATE), "--time-limit", "170", "-"],
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )
            container = av.open(process.stdout, format="h264", mode="r")
            for decoded in container.decode(video=0):
                if state["stop"]:
                    break
                got += 1
                put(frame=decoded, full=full)
        except Exception:
            pass
        finally:
            if process is not None:
                process.kill()
        failures = 0 if got > 5 else failures + 1
    if not state["stop"]:
        print("Android screen recording is not available here. Using screenshots.", flush=True)
        shots()


def record():
    while not state["stop"] and not state["first"]:
        time.sleep(0.2)
    if state["stop"]:
        return
    container = None
    try:
        image, frame = current()
        first = image if image is not None else frame.to_image()
        width, height = first.size[0] // 2 * 2, first.size[1] // 2 * 2
        container = av.open(os.path.join(OUT, "recording.mp4"), "w")
        try:
            stream = container.add_stream("libx264", rate=FPS)
        except Exception:
            stream = container.add_stream("mpeg4", rate=FPS)
        stream.width = width
        stream.height = height
        stream.pix_fmt = "yuv420p"
        stream.bit_rate = TOP_RATE
        began = time.time()
        count = 0
        while not state["stop"]:
            image, frame = current()
            picture = image if image is not None else frame.to_image()
            made = av.VideoFrame.from_image(picture).reformat(width=width, height=height, format="yuv420p")
            made.pts = count
            made.time_base = fractions.Fraction(1, FPS)
            for packet in stream.encode(made):
                container.mux(packet)
            count += 1
            time.sleep(max(0.0, began + count / FPS - time.time()))
        for packet in stream.encode():
            container.mux(packet)
        print("Recorded %d frames." % count, flush=True)
    except Exception as error:
        print("The recording failed: %r" % (error,), flush=True)
    finally:
        if container is not None:
            try:
                container.close()
            except Exception:
                pass


def current():
    with lock:
        return latest["image"], latest["frame"]


class Screen(MediaStreamTrack):
    kind = "video"

    def __init__(self):
        super().__init__()
        self.began = None
        self.count = 0
        self.blank = None

    async def recv(self):
        try:
            return await self.next()
        except Exception as error:
            print("Video frame failed: %r" % (error,), flush=True)
            raise

    async def next(self):
        now = time.time()
        if self.began is None:
            self.began = now
        self.count += 1
        due = self.began + self.count / FPS
        if due - now > 0:
            await asyncio.sleep(due - now)
        elif now - due > 1:
            self.began = now
            self.count = 0
        image, frame = current()
        while image is None and frame is None:
            await asyncio.sleep(0.2)
            image, frame = current()
            self.began = time.time()
            self.count = 0
        if frame is not None:
            made = frame.reformat(format="yuv420p")
        else:
            made = av.VideoFrame.from_image(image)
        size = (made.width, made.height)
        if self.blank is None:
            self.blank = size
        elif size != self.blank:
            made = made.reformat(width=self.blank[0], height=self.blank[1], format="yuv420p")
        made.pts = int((time.time() - self.began) * 90000)
        made.time_base = fractions.Fraction(1, 90000)
        state["sent"] += 1
        return made


def note(text):
    def push():
        channel = state["channel"]
        if channel is not None and channel.readyState == "open":
            channel.send(json.dumps({"t": "note", "s": text}))

    loop = state.get("loop")
    if loop is not None:
        loop.call_soon_threadsafe(push)


def once(text):
    if text not in state["notes"]:
        state["notes"].add(text)
        note(text)


def clean(text):
    return "".join(c for c in str(text) if c.isprintable())[:200]


def point(message, first, second):
    width, height = state["size"] or (0, 0)
    x = max(0.0, min(1.0, float(message.get(first, 0))))
    y = max(0.0, min(1.0, float(message.get(second, 0))))
    return int(x * width), int(y * height)


def limit(top):
    try:
        import aiortc.codecs.h264 as h264
        import aiortc.codecs.vpx as vpx

        for codec in (vpx, h264):
            codec.MAX_BITRATE = int(top)
            codec.MIN_BITRATE = min(150000, int(top))
            codec.DEFAULT_BITRATE = max(codec.MIN_BITRATE, int(top * 0.6))
    except Exception:
        pass


ANDROID_KEYS = {"back": "4", "home": "3", "recent": "187", "enter": "66", "backspace": "67", "power": "26", "tab": "61", "escape": "111"}
DESKTOP_KEYS = {"enter": "enter", "backspace": "backspace", "tab": "tab", "escape": "esc"}


def act(message):
    kind = message.get("t")
    if kind == "stop":
        state["stop"] = True
        return
    if kind == "cap":
        wanted = max(150, min(RATES[HEIGHT], int(message.get("kbps", RATES[HEIGHT])))) * 1000
        limit(min(TOP_RATE, wanted))
        return
    if not state["size"]:
        return
    if KIND == "apple":
        once("Taps and typing are not available on Apple simulators yet.")
        return
    if KIND == "android":
        if kind == "tap":
            x, y = point(message, "x", "y")
            run([adb(), "shell", "input", "tap", str(x), str(y)])
        elif kind == "swipe":
            x1, y1 = point(message, "x", "y")
            x2, y2 = point(message, "x2", "y2")
            wait = max(50, min(3000, int(message.get("ms", 300))))
            run([adb(), "shell", "input", "swipe", str(x1), str(y1), str(x2), str(y2), str(wait)])
        elif kind == "text":
            typed = clean(message.get("s", ""))
            safe = "".join("%s" if c == " " else ("\\" + c if c in "\\'\"`$&|;<>()*?~#" else c) for c in typed)
            if safe:
                run([adb(), "shell", "input", "text", safe])
        elif kind == "key":
            code = ANDROID_KEYS.get(str(message.get("k", "")))
            if code:
                run([adb(), "shell", "input", "keyevent", code])
        return
    try:
        if SYSTEM == "Linux":
            ticket = os.path.expanduser("~/.Xauthority")
            if not os.path.exists(ticket):
                open(ticket, "a").close()
        import pyautogui

        pyautogui.FAILSAFE = False
        if kind == "tap":
            x, y = point(message, "x", "y")
            pyautogui.click(x, y)
        elif kind == "swipe":
            x1, y1 = point(message, "x", "y")
            x2, y2 = point(message, "x2", "y2")
            pyautogui.moveTo(x1, y1)
            pyautogui.dragTo(x2, y2, duration=max(0.05, min(3.0, int(message.get("ms", 300)) / 1000)))
        elif kind == "text":
            pyautogui.write(clean(message.get("s", "")))
        elif kind == "key":
            key = DESKTOP_KEYS.get(str(message.get("k", "")))
            if key:
                pyautogui.press(key)
    except Exception as error:
        once("This machine did not accept the input: " + clean(error))


def keep(count):
    image, frame = current()
    try:
        picture = image if image is not None else (frame.to_image() if frame is not None else None)
        if picture is not None:
            picture.save(os.path.join(OUT, "screens", "%04d.jpg" % count), "JPEG", quality=80)
            return True
    except Exception:
        pass
    return False


async def probe(channel):
    block = bytes(16000)
    channel.send(json.dumps({"t": "probe", "n": 40 * len(block)}))
    for _ in range(40):
        channel.send(block)
        await asyncio.sleep(0)


async def session(loop):
    started = time.time()
    kept = 0.0
    count = 0
    told = 0.0
    last_sent = 0
    probed = False
    logged = 0.0
    while not state["stop"]:
        now = time.time()
        if now - started > LIMIT or (state["first"] and now - state["first"] > MINUTES * 60):
            break
        if KEEP and state["first"] and now - kept >= KEEP:
            kept = now
            if await loop.run_in_executor(None, keep, count + 1):
                count += 1
        channel = state["channel"]
        if now - logged >= 15:
            logged = now
            peer = state.get("peer")
            print(
                "status: frames=%d first=%s channel=%s buffered=%s peer=%s ice=%s"
                % (
                    state["sent"],
                    bool(state["first"]),
                    channel.readyState if channel is not None else "none",
                    channel.bufferedAmount if channel is not None else "-",
                    peer.connectionState if peer is not None else "none",
                    peer.iceConnectionState if peer is not None else "none",
                ),
                flush=True,
            )
        if channel is not None and channel.readyState == "open":
            if not probed:
                probed = True
                try:
                    await probe(channel)
                except Exception:
                    pass
            if now - told >= 2:
                span = now - told if told else 2
                rate = (state["sent"] - last_sent) / span
                last_sent = state["sent"]
                told = now
                if state["first"]:
                    width, height = fit(*state["size"]) if state["size"] else (0, 0)
                    left = int(MINUTES * 60 - (now - state["first"]))
                    channel.send(json.dumps({"t": "stats", "fps": round(rate, 1), "w": width, "h": height, "left": left, "want": FPS, "kind": KIND}))
                else:
                    channel.send(json.dumps({"t": "note", "s": "Waiting for the screen: the device is still starting."}))
        await asyncio.sleep(0.25)
    note("The session has ended.")
    await asyncio.sleep(1)


async def main():
    os.makedirs(os.path.join(OUT, "screens"), exist_ok=True)
    loop = asyncio.get_running_loop()
    state["loop"] = loop
    if Image is not None:
        source = android if KIND == "android" else shots if KIND == "apple" else screen
        threading.Thread(target=source, daemon=True).start()
    recorder = None
    if RECORD and Image is not None and RTCPeerConnection is not None:
        recorder = threading.Thread(target=record, daemon=True)
        recorder.start()
    offer = os.environ.get("AEMU_OFFER", "").strip()
    peer = None
    if offer and RTCPeerConnection is not None and Image is not None:
        try:
            wanted = json.loads(base64.b64decode(offer).decode("utf-8"))
            servers = [RTCIceServer(urls=url) for url in wanted.get("stun", [])][:4]
            limit(TOP_RATE)
            peer = RTCPeerConnection(RTCConfiguration(iceServers=servers))
            state["peer"] = peer

            @peer.on("datachannel")
            def opened(channel):
                state["channel"] = channel

                @channel.on("message")
                def got(message):
                    if isinstance(message, str):
                        try:
                            parsed = json.loads(message)
                        except Exception:
                            return
                        loop.run_in_executor(None, act, parsed)

            await peer.setRemoteDescription(RTCSessionDescription(sdp=wanted["sdp"], type=wanted["type"]))
            if "m=video" in wanted["sdp"]:
                peer.addTrack(Screen())
            await peer.setLocalDescription(await peer.createAnswer())
            reply = {"type": peer.localDescription.type, "sdp": peer.localDescription.sdp}
            folder = os.environ.get("AEMU_ANSWER_DIR", os.path.join(OUT, "answer"))
            os.makedirs(folder, exist_ok=True)
            with open(os.path.join(folder, "answer.json"), "w") as file:
                json.dump(reply, file)
            print("Live view is ready to connect: %d fps, %dp, up to %d kbps. Python %s." % (FPS, HEIGHT, TOP_RATE // 1000, platform.python_version()), flush=True)
        except Exception as error:
            print("Live view could not start: %s" % error, flush=True)
    elif offer:
        print("Live view is off: the connection library did not install.", flush=True)
    with open(os.path.join(OUT, "stream-ready"), "w") as file:
        file.write("1")
    try:
        await session(loop)
    finally:
        state["stop"] = True
        if recorder is not None:
            recorder.join(20)
        with open(os.path.join(OUT, "stream-done"), "w") as file:
            file.write("1")
        if peer is not None:
            await peer.close()


if __name__ == "__main__":
    asyncio.run(main())
    sys.exit(0)
