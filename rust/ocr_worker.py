#!/usr/bin/env python3
"""Persistent ddddocr worker for the Rust native platform engines.

Protocol: one JSON object per line over stdin/stdout (UTF-8).
  init      -> {"cmd": "init", "profile": "tixcraft", "homepage": ...,
                "app_root": ..., "config_key": ..., "ocr_captcha": {...}}
  init ok   <- {"ok": true, "model": "...", "loadMs": 0}
  classify  -> {"id": 1, "profile": "melon", "image_b64": "<png base64 or data URL>",
                "preprocess": "white_bg", "config_key": ...}
  result    <- {"id": 1, "ok": true, "text": "abcd", "ms": 0}
  quit      -> {"cmd": "quit"}

Profiles mirror src/nodriver_common.py::create_ocr_for_platform() plus FunOne:
  tixcraft  custom path / tixcraft_tm on TixCraft domains / universal / builtin fallback
  ibon      custom path / universal / builtin fallback (set_ranges(1))
  kham      builtin beta=False (UTK classic + RWD and Melon 6-char fonts), or a
            user custom path when one is configured
  melon     same as kham
  funone    builtin beta=False with set_ranges(5) (uppercase A-Z + 0-9)

Engines are cached per profile so switching platforms in one process never
restarts Python. Melon's transparent PNG is composited onto white before OCR.
All diagnostic prints are redirected to stderr so stdout only carries JSON.
"""

import base64
import contextlib
import io
import itertools
import json
import os
import sys
import time

_JSON_OUT = sys.stdout
sys.stdout = sys.stderr

_DEFAULT_UNIVERSAL_PATH = "assets/model/universal"
_TIXCRAFT_TM_PATH = "assets/model/tixcraft_tm"
_TIXCRAFT_HOMEPAGE_DOMAINS = ("tixcraft.com", "indievox.com", "ticketmaster.")
_UTK_HOMEPAGE_DOMAINS = (
    "kham.com.tw",
    "ticket.com.tw",
    "udnfunlife.com",
    "ctbcsports.com",
    "wdragons.com",
    "guardians.fami.life",
    "fubonbraves.com",
)
_MELON_HOMEPAGE_DOMAINS = ("melon.com",)


def _send(obj):
    _JSON_OUT.write(json.dumps(obj, ensure_ascii=False) + "\n")
    _JSON_OUT.flush()


def _resolve_path(app_root, path):
    if os.path.isabs(path):
        return path
    return os.path.join(app_root, path)


class _SequenceModel:
    """Decode the bundled ONNX models that already return CTC class IDs."""

    def __init__(self, session, metadata):
        import numpy as np

        self.session = session
        self.input_name = session.get_inputs()[0].name
        self.charset = metadata["charset"]
        self.width, self.height = metadata["image"]
        self.rgb = metadata["channel"] == 3
        # Match the normalization used by ddddocr 1.5.6 for imported models.
        self.mean = np.float32([0.485, 0.456, 0.406] if self.rgb else 0.456)
        self.std = np.float32([0.229, 0.224, 0.225] if self.rgb else 0.224)

    def classification(self, data):
        import numpy as np
        from PIL import Image

        with Image.open(io.BytesIO(data)) as image:
            width = self.width if self.width > 0 else max(1, int(image.width * self.height / image.height))
            image = image.resize((width, self.height), Image.Resampling.LANCZOS)
            pixels = np.asarray(image.convert("RGB" if self.rgb else "L"), dtype=np.float32)
        pixels = (pixels / 255 - self.mean) / self.std
        channels = pixels.transpose(2, 0, 1) if self.rgb else pixels[None]
        ids = self.session.run(None, {self.input_name: channels[None]})[0][0]
        return "".join(self.charset[i] for i, _ in itertools.groupby(ids) if i)


def _load_custom(ddddocr, model_dir):
    onnx_path = os.path.join(model_dir, "custom.onnx")
    charsets_path = os.path.join(model_dir, "charsets.json")
    if not (os.path.isfile(onnx_path) and os.path.isfile(charsets_path)):
        return None
    try:
        import onnxruntime as ort

        with open(charsets_path, encoding="utf-8") as f:
            metadata = json.load(f)
        if not metadata.get("word") and metadata.get("channel") in (1, 3):
            options = ort.SessionOptions()
            options.intra_op_num_threads = 2
            session = ort.InferenceSession(onnx_path, options, providers=["CPUExecutionProvider"])
            output = session.get_outputs()[0]
            if output.type == "tensor(int64)" and len(output.shape) == 2:
                return _SequenceModel(session, metadata)
        return ddddocr.DdddOcr(
            det=False,
            ocr=False,
            show_ad=False,
            import_onnx_path=onnx_path,
            charsets_path=charsets_path,
        )
    except Exception as exc:
        print("[OCR worker] failed to load model {}: {}".format(model_dir, exc), file=sys.stderr)
        return None


def _load_builtin(ddddocr, beta, ranges=1):
    ocr = ddddocr.DdddOcr(show_ad=False, beta=beta)
    if ranges is not None:
        try:
            ocr.set_ranges(ranges)
        except Exception:
            pass
    return ocr


def _domain_match(homepage, domains):
    low = str(homepage or "").lower()
    return any(domain in low for domain in domains)


def _profile_from_homepage(homepage):
    if _domain_match(homepage, _TIXCRAFT_HOMEPAGE_DOMAINS):
        return "tixcraft"
    if "funone" in str(homepage or "").lower():
        return "funone"
    if _domain_match(homepage, _MELON_HOMEPAGE_DOMAINS):
        return "melon"
    if _domain_match(homepage, _UTK_HOMEPAGE_DOMAINS):
        return "kham"
    return "ibon"


def _create_ocr(ddddocr, init_msg, profile):
    cfg = init_msg.get("ocr_captcha") or {}
    homepage = str(init_msg.get("homepage") or "")
    app_root = str(init_msg.get("app_root") or ".")
    beta = bool(cfg.get("beta", True))
    use_universal = bool(cfg.get("use_universal", True))
    user_path = str(cfg.get("path") or "")
    custom_override = bool(user_path) and user_path != _DEFAULT_UNIVERSAL_PATH
    profile = profile or _profile_from_homepage(homepage)

    if profile == "tixcraft":
        if not use_universal:
            return _load_builtin(ddddocr, beta, ranges=1), "builtin"
        if custom_override:
            model = _load_custom(ddddocr, _resolve_path(app_root, user_path))
            if model is not None:
                return model, "custom"
            return _load_builtin(ddddocr, beta, ranges=1), "builtin"
        if _domain_match(homepage, _TIXCRAFT_HOMEPAGE_DOMAINS):
            model = _load_custom(ddddocr, _resolve_path(app_root, _TIXCRAFT_TM_PATH))
            if model is not None:
                return model, "tixcraft_tm"
        model = _load_custom(ddddocr, _resolve_path(app_root, user_path or _DEFAULT_UNIVERSAL_PATH))
        if model is not None:
            return model, "universal"
        return _load_builtin(ddddocr, beta, ranges=1), "builtin"

    if profile == "funone":
        # FunOne always uses the builtin model with A-Z0-9 only.
        return _load_builtin(ddddocr, beta=False, ranges=5), "builtin"

    if profile in ("kham", "melon"):
        if use_universal and custom_override:
            model = _load_custom(ddddocr, _resolve_path(app_root, user_path))
            if model is not None:
                return model, "custom"
        # UTK / Melon fonts need ddddocr's builtin model; beta=True rejects
        # 4-char UTK images and set_ranges(1) truncates Melon's 6 chars.
        return _load_builtin(ddddocr, beta=False, ranges=None), "builtin"

    # ibon and any generic profile
    if not use_universal:
        return _load_builtin(ddddocr, beta, ranges=1), "builtin"
    path = user_path if custom_override else _DEFAULT_UNIVERSAL_PATH
    model = _load_custom(ddddocr, _resolve_path(app_root, path))
    if model is not None:
        return model, "custom" if custom_override else "universal"
    return _load_builtin(ddddocr, beta, ranges=1), "builtin"


def _warmup(ocr):
    try:
        from PIL import Image

        buf = io.BytesIO()
        Image.new("RGB", (120, 40), "white").save(buf, format="PNG")
        ocr.classification(buf.getvalue())
    except Exception:
        pass


def _ensure_engine(state, profile, init_msg, ddddocr):
    key = state.get("config_key") or ""
    if state.get("engine_key") != key:
        state["engines"] = {}
        state["models"] = {}
        state["engine_key"] = key
    engines = state.setdefault("engines", {})
    if profile in engines:
        return engines[profile], state.setdefault("models", {}).get(profile, "unknown")
    ocr, model_name = _create_ocr(ddddocr, init_msg, profile)
    engines[profile] = ocr
    state.setdefault("models", {})[profile] = model_name
    return ocr, model_name


def _prepare_melon_captcha_image(image_bytes):
    """Composite Melon's transparent PNG onto white before OCR."""
    try:
        from PIL import Image

        with Image.open(io.BytesIO(image_bytes)) as img:
            has_alpha = "A" in img.getbands() or "transparency" in img.info
            if not has_alpha:
                return image_bytes
            rgba = img.convert("RGBA")
            background = Image.new("RGB", rgba.size, (255, 255, 255))
            background.paste(rgba, mask=rgba.getchannel("A"))
            out = io.BytesIO()
            background.save(out, format="PNG")
            return out.getvalue()
    except Exception:
        return image_bytes


def _handle_init(msg, state):
    try:
        import ddddocr

        started = time.perf_counter()
        profile = msg.get("profile") or _profile_from_homepage(msg.get("homepage"))
        state["init"] = {
            "homepage": msg.get("homepage") or "",
            "app_root": msg.get("app_root") or ".",
            "ocr_captcha": msg.get("ocr_captcha") or {},
        }
        state["config_key"] = msg.get("config_key") or ""
        state["profile"] = profile
        state["engines"] = {}
        state["models"] = {}
        state["engine_key"] = state["config_key"]
        with contextlib.redirect_stdout(sys.stderr):
            ocr, model_name = _ensure_engine(state, profile, state["init"], ddddocr)
            _warmup(ocr)
        state["ocr"] = ocr
        _send(
            {
                "ok": True,
                "model": model_name,
                "profile": profile,
                "loadMs": round((time.perf_counter() - started) * 1000.0, 1),
            }
        )
    except Exception as exc:
        state["ocr"] = None
        _send({"ok": False, "error": "{}: {}".format(type(exc).__name__, exc)})


def _handle_classify(msg, state):
    request_id = msg.get("id")
    try:
        import ddddocr

        profile = msg.get("profile") or state.get("profile") or "ibon"
        key = msg.get("config_key")
        if key is not None:
            state["config_key"] = key
        init_msg = state.get("init") or {"homepage": msg.get("homepage") or ""}
        with contextlib.redirect_stdout(sys.stderr):
            ocr, _model = _ensure_engine(state, profile, init_msg, ddddocr)
        state["ocr"] = ocr
        raw = msg.get("image_b64") or ""
        if "," in raw:
            raw = raw.split(",", 1)[1]
        img_bytes = base64.b64decode(raw)
        if msg.get("preprocess") == "white_bg" or profile == "melon":
            img_bytes = _prepare_melon_captcha_image(img_bytes)
        started = time.perf_counter()
        with contextlib.redirect_stdout(sys.stderr):
            text = ocr.classification(img_bytes)
        if isinstance(text, dict):
            text = text.get("text", "")
        _send(
            {
                "id": request_id,
                "ok": True,
                "text": str(text or ""),
                "ms": round((time.perf_counter() - started) * 1000.0, 1),
            }
        )
    except Exception as exc:
        _send({"id": request_id, "ok": False, "error": "{}: {}".format(type(exc).__name__, exc)})


def main():
    state = {"ocr": None}
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except Exception:
            continue
        cmd = msg.get("cmd")
        if cmd == "init":
            _handle_init(msg, state)
        elif cmd == "quit":
            break
        elif "image_b64" in msg:
            _handle_classify(msg, state)


if __name__ == "__main__":
    main()
