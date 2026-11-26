#!/usr/bin/env python3
"""Controid Control Center — SekaiPop GTK4 / Libadwaita native Linux interface."""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime
import html
import ipaddress
import json
import math
import os
from pathlib import Path
import queue
import re
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time
from typing import Any, Callable
import webbrowser

try:
    import tomllib
except ImportError as exc:  # pragma: no cover
    raise SystemExit(f"Python >= 3.11 required (missing tomllib): {exc}") from exc

import cairo
import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Adw", "1")
gi.require_version("Gdk", "4.0")
from gi.repository import Adw, Gdk, Gio, GLib, Gtk, Pango

APP_ID = "org.controid.ControlCenter"
CONTROL_APP_ID = "org.controid.UniversalControl"
SERVICE_NAME = "controid.service"
DEFAULT_SERVICE_UUID = "0000a001-0000-1000-8000-00805f9b34fb"
MAX_IPC_LINE_BYTES = 64 * 1024
HYPRLAND_CONTROL_SNIPPET = (
    "bind = SUPER SHIFT, M, exec, controid control --toggle\n"
    "windowrule = float on, center on, match:class ^(org\\.controid\\.UniversalControl)$"
)

STATE_LABELS = {
    "idle": "En espera (desconectado)",
    "connecting_ble": "Conectando por Bluetooth LE…",
    "connecting_wifi": "Conectando por Wi-Fi / LAN…",
    "authenticating": "Autenticando sesión (Ed25519)…",
    "connected": "Conectado",
    "suspended": "Suspendido",
    "offline": "Demonio detenido",
}


# ---------------------------------------------------------------------------
# SekaiPop Theme & Palette Engine (aligned 1:1 with Android SekaiTheme.kt)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class SekaiUnitPalette:
    id: str
    name: str
    border: str
    accent_a: str
    accent_b: str
    deep: str
    divider: str
    hover_tint: str
    pink_accent: str
    mono: bool = False


@dataclass(frozen=True)
class SekaiResolvedTheme:
    palette: SekaiUnitPalette
    is_dark: bool
    surface: str
    surface_hover: str
    ring_white: str
    line: str
    line_shadow: str
    ink: str
    ink_sub: str
    chip_fill: str
    chip_ink: str
    backdrop_wash: str
    accent_a: str
    accent_b: str
    pink_accent: str
    attribute_colors: tuple[str, ...]


SEKAI_PALETTES: tuple[SekaiUnitPalette, ...] = (
    SekaiUnitPalette(
        id="mono",
        name="Monochrome",
        border="#444444",
        accent_a="#F4F4F4",
        accent_b="#BDBDBD",
        deep="#1A1A1A",
        divider="#ECECEC",
        hover_tint="#E9E9E9",
        pink_accent="#9E9E9E",
        mono=True,
    ),
    SekaiUnitPalette(
        id="warm_terracotta",
        name="Terracotta (SekaiPop)",
        border="#561E18",
        accent_a="#F2A396",
        accent_b="#DFC38C",
        deep="#1A1110",
        divider="#F5DDDA",
        hover_tint="#FFEFEA",
        pink_accent="#E8889E",
    ),
    SekaiUnitPalette(
        id="vs",
        name="Virtual Singer",
        border="#555473",
        accent_a="#04FEEE",
        accent_b="#00FFCB",
        deep="#232235",
        divider="#E4E4EC",
        hover_tint="#D9FFF6",
        pink_accent="#FF8FD6",
    ),
    SekaiUnitPalette(
        id="leoneed",
        name="Leo/need",
        border="#2D3775",
        accent_a="#8EA3FF",
        accent_b="#9FD8FF",
        deep="#181E3F",
        divider="#DEE1F2",
        hover_tint="#F1F9FF",
        pink_accent="#FF8FD6",
    ),
    SekaiUnitPalette(
        id="mmj",
        name="MORE MORE JUMP!",
        border="#39662D",
        accent_a="#A4EE55",
        accent_b="#7FE9A8",
        deep="#223C1B",
        divider="#E3F1DF",
        hover_tint="#ECFCF2",
        pink_accent="#FF8FD6",
    ),
    SekaiUnitPalette(
        id="vbs",
        name="Vivid BAD SQUAD",
        border="#561938",
        accent_a="#FF5C9A",
        accent_b="#FF96C0",
        deep="#43142C",
        divider="#F5DBE8",
        hover_tint="#FFEFF6",
        pink_accent="#FF8FD6",
    ),
    SekaiUnitPalette(
        id="wxs",
        name="Wonderlands×Showtime",
        border="#6A3C11",
        accent_a="#FFA51F",
        accent_b="#FFD54A",
        deep="#4B2A0C",
        divider="#F9E7D7",
        hover_tint="#FFF9E4",
        pink_accent="#FF8FD6",
    ),
    SekaiUnitPalette(
        id="nightcord",
        name="Nightcord at 25:00",
        border="#43285F",
        accent_a="#C08CF2",
        accent_b="#E2B5FF",
        deep="#2B1A3D",
        divider="#E8DFF1",
        hover_tint="#FBF4FF",
        pink_accent="#FF8FD6",
    ),
)


def _hex_to_rgb(hex_color: str) -> tuple[float, float, float]:
    h = hex_color.strip().lstrip("#")
    return tuple(int(h[i : i + 2], 16) / 255.0 for i in (0, 2, 4))  # type: ignore[return-value]


def _rgb_to_hex(rgb: tuple[float, float, float]) -> str:
    r = max(0, min(255, round(rgb[0] * 255)))
    g = max(0, min(255, round(rgb[1] * 255)))
    b = max(0, min(255, round(rgb[2] * 255)))
    return f"#{r:02X}{g:02X}{b:02X}"


def _lerp_hex(a: str, b: str, t: float) -> str:
    ra, ga, ba = _hex_to_rgb(a)
    rb, gb, bb = _hex_to_rgb(b)
    return _rgb_to_hex((ra + (rb - ra) * t, ga + (gb - ga) * t, ba + (bb - ba) * t))


def _hex_rgba(hex_color: str, alpha: float) -> str:
    r = int(hex_color[1:3], 16)
    g = int(hex_color[3:5], 16)
    b = int(hex_color[5:7], 16)
    return f"rgba({r}, {g}, {b}, {alpha:.3f})"


def resolve_sekai_theme(palette_id: str, is_dark: bool) -> SekaiResolvedTheme:
    palette = next((p for p in SEKAI_PALETTES if p.id == palette_id), SEKAI_PALETTES[0])
    attrs = (
        ("#E4E4E4", "#B0B0B0", "#F6F6F6", "#8C8C8C", "#CECECE")
        if palette.mono
        else ("#8EE3EF", "#FF9ECB", "#FFE066", "#B39DDB", "#A5E6A5")
    )
    if not is_dark:
        return SekaiResolvedTheme(
            palette=palette,
            is_dark=False,
            surface="#FFFDF9",
            surface_hover=palette.hover_tint,
            ring_white="#FFFFFF",
            line=palette.border,
            line_shadow=palette.border,
            ink=palette.border,
            ink_sub=_hex_rgba(palette.border, 0.70),
            chip_fill=_lerp_hex("#FFFFFF", palette.border, 0.11),
            chip_ink=palette.border,
            backdrop_wash=_lerp_hex("#FAF5F0", palette.accent_b, 0.10),
            accent_a=palette.accent_a,
            accent_b=palette.accent_b,
            pink_accent=palette.pink_accent,
            attribute_colors=attrs,
        )

    dark_surface = _lerp_hex(palette.deep, "#FFFFFF", 0.08)
    dark_hover = _lerp_hex(dark_surface, "#FFFFFF", 0.12)
    dark_shadow = _lerp_hex(palette.deep, "#000000", 0.45)
    dark_line = _lerp_hex(palette.border, "#FFFFFF", 0.22)
    dark_wash = _lerp_hex(palette.deep, palette.accent_b, 0.08)
    return SekaiResolvedTheme(
        palette=palette,
        is_dark=True,
        surface=dark_surface,
        surface_hover=dark_hover,
        ring_white=_lerp_hex("#FFFFFF", palette.border, 0.12),
        line=dark_line,
        line_shadow=dark_shadow,
        ink=palette.divider,
        ink_sub=_hex_rgba(palette.divider, 0.74),
        chip_fill=_lerp_hex(palette.deep, "#FFFFFF", 0.16),
        chip_ink="#FFFFFF",
        backdrop_wash=dark_wash,
        accent_a=palette.accent_a,
        accent_b=palette.accent_b,
        pink_accent=palette.pink_accent,
        attribute_colors=attrs,
    )


def build_sekai_css(t: SekaiResolvedTheme) -> str:
    accent_ink = "#1A1110"
    surface_soft = _hex_rgba(t.surface, 0.94)
    surface_glass = _hex_rgba(t.surface, 0.88)
    pill_selected = t.ring_white if t.is_dark else t.ink
    pill_selected_ink = "#1A1110" if t.is_dark else "#FFFFFF"
    card_shadow = _hex_rgba(t.line_shadow, 0.88)
    sub_tint = _hex_rgba(t.ink, 0.08 if not t.is_dark else 0.12)

    return f"""
window.sekai-window,
window.sekai-window > widget,
.sekai-root,
.sekai-root scrolledwindow,
.sekai-root viewport,
.sekai-root preferencespage,
.sekai-root preferencespage > scrolledwindow,
.sekai-root preferencespage > scrolledwindow > viewport {{
    background: transparent;
    color: {t.ink};
}}

.sekai-header {{
    background: transparent;
    border: none;
    box-shadow: none;
    padding: 4px 8px;
}}

window.sekai-window headerbar.sekai-headerbar,
headerbar.sekai-headerbar {{
    background-image: none;
    background-color: {surface_glass};
    border: 2.2px solid {t.line};
    border-radius: 18px;
    box-shadow: 0 3px 0 {card_shadow};
    margin: 8px 14px 6px 14px;
    padding: 4px 10px;
    min-height: 48px;
    color: {t.ink};
}}

.sekai-bottom-bar {{
    background-image: none;
    background-color: {surface_glass};
    border: 2.2px solid {t.line};
    border-radius: 18px;
    box-shadow: 0 3px 0 {card_shadow};
    margin: 4px 12px 10px 12px;
    padding: 4px;
}}

viewswitcher button,
viewswitcherbar button {{
    border-radius: 12px;
    border: 1.5px solid transparent;
    padding: 4px 10px;
    color: {t.ink_sub};
    font-weight: 700;
    background: transparent;
}}

viewswitcher button:hover,
viewswitcherbar button:hover {{
    background: {t.surface_hover};
    color: {t.ink};
}}

viewswitcher button:checked,
viewswitcherbar button:checked {{
    background: {pill_selected};
    color: {pill_selected_ink};
    border: 1.8px solid {t.line};
    box-shadow: 0 2px 0 {card_shadow};
}}

.sekai-plate {{
    background: {surface_soft};
    border: 2.3px solid {t.line};
    border-radius: 18px;
    box-shadow: 0 4px 0 {card_shadow};
    padding: 12px 14px;
    color: {t.ink};
}}

.sekai-plate-tight {{
    background: {surface_soft};
    border: 2.2px solid {t.line};
    border-radius: 16px;
    box-shadow: 0 3px 0 {card_shadow};
    padding: 8px 10px;
    color: {t.ink};
}}

.sekai-hero {{
    background: {surface_soft};
    border: 2.4px solid {t.line};
    border-radius: 20px;
    box-shadow: 0 4px 0 {card_shadow};
    padding: 10px 14px;
}}
.sekai-diamond-ic {{
    color: #1A1110;
}}

.sekai-chip {{
    background: {t.chip_fill};
    color: {t.chip_ink};
    border: 1.8px solid {t.line};
    border-radius: 999px;
    padding: 4px 11px;
    font-size: 12px;
    font-weight: 800;
}}

.sekai-chip-accent {{
    background: {t.accent_a};
    color: {accent_ink};
    border: 1.8px solid {t.line};
    border-radius: 999px;
    padding: 4px 11px;
    font-size: 12px;
    font-weight: 800;
}}

.sekai-floating-pill {{
    background: {surface_glass};
    border: 2.2px solid {t.line};
    border-radius: 999px;
    box-shadow: 0 3px 0 {card_shadow};
    padding: 4px 6px;
}}

button.sekai-btn {{
    background-image: none;
    background-color: {t.surface};
    color: {t.ink};
    border: 2px solid {t.line};
    border-radius: 12px;
    box-shadow: 0 2px 0 {card_shadow};
    padding: 6px 12px;
    font-weight: 700;
    min-height: 32px;
}}

button.sekai-btn:hover {{
    background-color: {t.surface_hover};
}}

button.sekai-btn:active {{
    box-shadow: 0 0 0 {card_shadow};
}}

button.sekai-btn-pill {{
    background-image: none;
    background-color: {t.surface};
    color: {t.ink};
    border: 2px solid {t.line};
    border-radius: 999px;
    box-shadow: 0 2px 0 {card_shadow};
    padding: 5px 12px;
    font-weight: 800;
    min-height: 30px;
}}

button.sekai-btn-pill:hover {{
    background-color: {t.surface_hover};
}}

button.sekai-icon-btn {{
    background-image: none;
    background-color: {t.surface};
    color: {t.ink};
    border: 2px solid {t.line};
    border-radius: 12px;
    box-shadow: 0 2px 0 {card_shadow};
    padding: 4px;
    min-width: 34px;
    min-height: 34px;
}}

button.sekai-icon-btn:hover {{
    background-color: {t.surface_hover};
}}

button.sekai-active {{
    background-image: none;
    background-color: {pill_selected};
    color: {pill_selected_ink};
    border: 2px solid {t.line};
    box-shadow: 0 2px 0 {card_shadow};
}}

button.sekai-active:hover {{
    background-color: {pill_selected};
    opacity: 0.92;
}}

button.sekai-accent,
button.suggested-action {{
    background-image: none;
    background-color: {t.accent_a};
    color: {accent_ink};
    border: 2px solid {t.line};
    border-radius: 12px;
    box-shadow: 0 2px 0 {card_shadow};
    font-weight: 800;
    padding: 6px 14px;
}}

button.sekai-accent:hover,
button.suggested-action:hover {{
    background-color: {t.accent_b};
    color: {accent_ink};
}}

button.sekai-danger {{
    background-image: none;
    background-color: {t.pink_accent};
    color: {accent_ink};
    border: 2px solid {t.line};
    border-radius: 12px;
    box-shadow: 0 2px 0 {card_shadow};
    font-weight: 800;
}}

.sekai-stat-card {{
    background: {surface_soft};
    border: 2.2px solid {t.line};
    border-radius: 16px;
    box-shadow: 0 3px 0 {card_shadow};
    padding: 10px 12px;
}}

.sekai-card,
.sekai-tile {{
    background: {surface_soft};
    border: 2.2px solid {t.line};
    border-radius: 16px;
    box-shadow: 0 3px 0 {card_shadow};
    padding: 12px 14px;
    color: {t.ink};
}}

.sekai-drop-zone {{
    border-style: dashed;
}}

.sekai-drop-zone.sekai-drop-active {{
    background: {t.surface_hover};
    border-color: {t.accent_a};
}}

.sekai-touchpad {{
    background: {t.surface};
    border: 2.3px solid {t.line};
    border-radius: 16px;
    box-shadow: 0 3px 0 {card_shadow};
}}

.sekai-touchpad.sekai-touchpad-active {{
    border-color: {t.accent_a};
}}

.sekai-stat-title {{
    color: {t.ink_sub};
    font-size: 11px;
    font-weight: 800;
}}

.sekai-stat-val {{
    color: {t.ink};
    font-size: 15px;
    font-weight: 900;
}}

.sekai-muted {{
    color: {t.ink_sub};
}}

preferencesgroup > box > label.title {{
    color: {t.ink};
    font-weight: 800;
    font-size: 15px;
}}

preferencesgroup > box > label.description {{
    color: {t.ink_sub};
}}

list.boxed-list,
preferencesgroup list.boxed-list {{
    background: {surface_soft};
    border: 2.3px solid {t.line};
    border-radius: 18px;
    box-shadow: 0 4px 0 {card_shadow};
}}

list.boxed-list > row {{
    background: transparent;
    color: {t.ink};
    border-bottom: 1px solid {sub_tint};
}}

list.boxed-list > row:last-child {{
    border-bottom: none;
}}

frame.sekai-frame,
.sekai-root frame {{
    background: {t.surface};
    border: 2.2px solid {t.line};
    border-radius: 16px;
    box-shadow: 0 3px 0 {card_shadow};
}}

.sekai-root textview,
.sekai-root textview text {{
    background: {t.surface};
    color: {t.ink};
}}
"""


# ---------------------------------------------------------------------------
# Paths, Config, IPC & Host Integration Helpers
# ---------------------------------------------------------------------------


def xdg_config_home() -> Path:
    return Path(os.environ.get("XDG_CONFIG_HOME") or (Path.home() / ".config"))


def xdg_state_home() -> Path:
    return Path(os.environ.get("XDG_STATE_HOME") or (Path.home() / ".local" / "state"))


def xdg_runtime_dir() -> Path:
    return Path(os.environ.get("XDG_RUNTIME_DIR") or "/tmp")


def config_path() -> Path:
    return xdg_config_home() / "controid" / "config.toml"


def gui_prefs_path() -> Path:
    return xdg_config_home() / "controid" / "gui_prefs.json"


def socket_path() -> Path:
    return xdg_runtime_dir() / "controid" / "daemon.sock"


def daemon_log_path() -> Path:
    return xdg_state_home() / "controid" / "controidd.log"


def autostart_desktop_path() -> Path:
    return xdg_config_home() / "autostart" / "controidd.desktop"


def load_gui_prefs() -> dict[str, Any]:
    defaults = {"palette_id": "mono", "dark_mode": True}
    path = gui_prefs_path()
    if path.is_file():
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
            if isinstance(data, dict):
                defaults.update({k: v for k, v in data.items() if k in defaults})
        except Exception:
            pass
    return defaults


def save_gui_prefs(prefs: dict[str, Any]) -> None:
    path = gui_prefs_path()
    try:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(prefs, indent=2), encoding="utf-8")
    except Exception:
        pass


def resolve_controid_bin(tool: str) -> str | None:
    found = shutil.which(tool)
    if found:
        return found
    candidate = Path.home() / ".local" / "bin" / tool
    if candidate.is_file() and os.access(candidate, os.X_OK):
        return str(candidate)
    return None


def detect_session_kind() -> str:
    if os.environ.get("WAYLAND_DISPLAY"):
        return "wayland"
    if os.environ.get("DISPLAY"):
        return "x11"
    return "headless"


def apply_sekai_css(
    css_provider: Gtk.CssProvider | None = None,
    prefs: dict[str, Any] | None = None,
) -> tuple[SekaiResolvedTheme, Gtk.CssProvider]:
    resolved_prefs = prefs or load_gui_prefs()
    theme = resolve_sekai_theme(
        str(resolved_prefs.get("palette_id", "mono")),
        bool(resolved_prefs.get("dark_mode", True)),
    )
    mgr = Adw.StyleManager.get_default()
    mgr.set_color_scheme(Adw.ColorScheme.FORCE_DARK if theme.is_dark else Adw.ColorScheme.FORCE_LIGHT)
    provider = css_provider
    if provider is None:
        provider = Gtk.CssProvider()
        display = Gdk.Display.get_default()
        if display is not None:
            Gtk.StyleContext.add_provider_for_display(
                display,
                provider,
                Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION,
            )
    provider.load_from_data(build_sekai_css(theme).encode("utf-8"))
    return theme, provider


def launch_gui_detached(*extra_args: str) -> tuple[bool, str]:
    script_path = Path(__file__).resolve()
    if script_path.is_file():
        cmd = [sys.executable, str(script_path), *extra_args]
    else:
        exe = resolve_controid_bin("controid-gui")
        if not exe:
            return False, "No se encontró el binario controid-gui"
        cmd = [exe, *extra_args]
    try:
        subprocess.Popen(
            cmd,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        return True, "Ventana iniciada"
    except Exception as exc:
        return False, str(exc)


def has_systemd_user() -> bool:
    if not Path("/run/systemd/system").is_dir() or not shutil.which("systemctl"):
        return False
    rc, _, _ = run_cmd(["systemctl", "--user", "show-environment"], timeout=1.5)
    return rc == 0


def default_config() -> dict[str, Any]:
    return {
        "device": {
            "mac_address": "",
            "service_uuid": DEFAULT_SERVICE_UUID,
            "hotspot_ssid": "",
            "peer_ed25519_pubkey_hex": None,
        },
        "network": {
            "reconnect_cooldown_secs": 30,
            "max_retries": 4,
            "tcp_port": 55777,
            "discovery_port": 55778,
            "gateway_ip": "192.168.43.1",
            "connection_mode": "auto",
            "direct_host": "",
            "auto_hotspot": False,
            "auto_connect_lan": True,
            "require_encryption": True,
        },
        "streaming": {
            "max_fps": 60,
            "bitrate_mbps": 8,
            "codec_mime": "video/avc",
        },
        "files": {
            "mount_point": "~/Controid",
            "auto_mount": True,
        },
        "continuity": {
            "notifications_enabled": True,
            "auto_open_handoff_urls": True,
            "sync_phone_media": True,
            "downloads_dir": "~/Downloads/Controid",
            "auto_copy_otp": True,
            "auto_pause_pc_media": True,
            "battery_alerts": True,
        },
    }


def deep_merge_config(base: dict[str, Any], patch: dict[str, Any]) -> dict[str, Any]:
    out = json.loads(json.dumps(base))
    for section in ("device", "network", "streaming", "files", "continuity"):
        src = patch.get(section)
        if isinstance(src, dict):
            out[section].update({k: v for k, v in src.items() if k in out[section]})
    return out


def load_config_file() -> dict[str, Any]:
    cfg = default_config()
    path = config_path()
    if path.exists():
        with path.open("rb") as fh:
            parsed = tomllib.load(fh)
        cfg = deep_merge_config(cfg, parsed)
    return cfg


def _toml_quote(value: str) -> str:
    escaped = (
        value.replace("\\", "\\\\")
        .replace('"', '\\"')
        .replace("\n", "\\n")
        .replace("\r", "\\r")
        .replace("\t", "\\t")
    )
    return f'"{escaped}"'


def save_config_file(cfg: dict[str, Any]) -> Path:
    path = config_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    os.chmod(path.parent, 0o700)

    dev = cfg["device"]
    net = cfg["network"]
    st = cfg["streaming"]
    files_cfg = cfg["files"]
    continuity_cfg = cfg.get("continuity", {})

    lines = [
        "[device]",
        f"mac_address = {_toml_quote(str(dev.get('mac_address', '')).strip().upper())}",
        f"service_uuid = {_toml_quote(str(dev.get('service_uuid', DEFAULT_SERVICE_UUID)).strip() or DEFAULT_SERVICE_UUID)}",
        f"hotspot_ssid = {_toml_quote(str(dev.get('hotspot_ssid', '')).strip())}",
    ]
    pubkey = dev.get("peer_ed25519_pubkey_hex")
    if isinstance(pubkey, str) and pubkey.strip():
        lines.append(f"peer_ed25519_pubkey_hex = {_toml_quote(pubkey.strip())}")

    lines.extend(
        [
            "",
            "[network]",
            f"reconnect_cooldown_secs = {int(net.get('reconnect_cooldown_secs', 30))}",
            f"max_retries = {int(net.get('max_retries', 4))}",
            f"tcp_port = {int(net.get('tcp_port', 55777))}",
            f"discovery_port = {int(net.get('discovery_port', 55778))}",
            f"gateway_ip = {_toml_quote(str(net.get('gateway_ip', '192.168.43.1')).strip() or '192.168.43.1')}",
            f"connection_mode = {_toml_quote(str(net.get('connection_mode', 'auto')).strip().lower() or 'auto')}",
            f"direct_host = {_toml_quote(str(net.get('direct_host', '')).strip())}",
            f"auto_hotspot = {'true' if bool(net.get('auto_hotspot', False)) else 'false'}",
            f"auto_connect_lan = {'true' if bool(net.get('auto_connect_lan', True)) else 'false'}",
            f"require_encryption = {'true' if bool(net.get('require_encryption', True)) else 'false'}",
            "",
            "[streaming]",
            f"max_fps = {int(st.get('max_fps', 60))}",
            f"bitrate_mbps = {int(st.get('bitrate_mbps', 8))}",
            f"codec_mime = {_toml_quote(str(st.get('codec_mime', 'video/avc')).strip() or 'video/avc')}",
            "",
            "[files]",
            f"mount_point = {_toml_quote(str(files_cfg.get('mount_point', '~/Controid')).strip() or '~/Controid')}",
            f"auto_mount = {'true' if bool(files_cfg.get('auto_mount', True)) else 'false'}",
            "",
            "[continuity]",
            f"notifications_enabled = {'true' if bool(continuity_cfg.get('notifications_enabled', True)) else 'false'}",
            f"auto_open_handoff_urls = {'true' if bool(continuity_cfg.get('auto_open_handoff_urls', True)) else 'false'}",
            f"sync_phone_media = {'true' if bool(continuity_cfg.get('sync_phone_media', True)) else 'false'}",
            f"downloads_dir = {_toml_quote(str(continuity_cfg.get('downloads_dir', '~/Downloads/Controid')).strip() or '~/Downloads/Controid')}",
            f"auto_copy_otp = {'true' if bool(continuity_cfg.get('auto_copy_otp', True)) else 'false'}",
            f"auto_pause_pc_media = {'true' if bool(continuity_cfg.get('auto_pause_pc_media', True)) else 'false'}",
            f"battery_alerts = {'true' if bool(continuity_cfg.get('battery_alerts', True)) else 'false'}",
            "",
        ]
    )

    tmp = path.with_name(f".config.toml.tmp.{os.getpid()}")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write("\n".join(lines))
        fh.flush()
        os.fsync(fh.fileno())
    os.chmod(tmp, 0o600)
    os.replace(tmp, path)
    os.chmod(path, 0o600)
    return path


class IpcError(RuntimeError):
    def __init__(self, code: int, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


def ipc_call(method: str, params: dict[str, Any] | None = None, timeout: float = 10.0) -> Any:
    sock_file = socket_path()
    if not sock_file.exists():
        raise FileNotFoundError(f"Socket IPC no encontrado: {sock_file}")

    req = {"id": 1, "method": method, "params": params or {}}
    payload = (json.dumps(req) + "\n").encode("utf-8")

    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
        sock.settimeout(timeout)
        sock.connect(str(sock_file))
        sock.sendall(payload)

        chunks: list[bytes] = []
        total = 0
        while True:
            data = sock.recv(4096)
            if not data:
                break
            chunks.append(data)
            total += len(data)
            if b"\n" in data:
                break
            if total > MAX_IPC_LINE_BYTES:
                raise RuntimeError("Respuesta IPC excede el límite de 64 KiB")

    raw = b"".join(chunks).split(b"\n", 1)[0].decode("utf-8", errors="replace").strip()
    if not raw:
        raise RuntimeError("El demonio cerró la conexión IPC sin responder")
    resp = json.loads(raw)
    if resp.get("error"):
        err = resp["error"]
        raise IpcError(int(err.get("code", -1)), str(err.get("message", "Error IPC")))
    return resp.get("result")


def run_cmd(args: list[str], timeout: float = 5.0) -> tuple[int, str, str]:
    try:
        proc = subprocess.run(
            args,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
            check=False,
        )
        return proc.returncode, proc.stdout.strip(), proc.stderr.strip()
    except FileNotFoundError:
        return 127, "", f"Comando no encontrado: {args[0]}"
    except subprocess.TimeoutExpired:
        return 124, "", f"Tiempo agotado ejecutando: {' '.join(args)}"


def get_paired_bt_devices() -> list[dict[str, Any]]:
    rc, out, _ = run_cmd(["bluetoothctl", "devices", "Paired"], timeout=3.0)
    if rc != 0 or not out:
        rc, out, _ = run_cmd(["bluetoothctl", "devices", "Bonded"], timeout=3.0)
    devices: list[dict[str, Any]] = []
    if rc == 0 and out:
        for line in out.splitlines():
            m = re.match(r"^Device\s+([0-9A-Fa-f:]{17})\s*(.*)$", line.strip())
            if m:
                mac = m.group(1).upper()
                name = m.group(2).strip() or None
                devices.append({"mac_address": mac, "name": name, "paired": True, "connected": False})
    return devices


def _strip_ansi(text: str) -> str:
    return re.sub(r"\x1b\[[0-9;]*[A-Za-z]", "", text)


def get_saved_wifi_ssids() -> list[str]:
    ssids: list[str] = []
    if shutil.which("nmcli"):
        rc, out, _ = run_cmd(["nmcli", "-t", "-f", "NAME,TYPE", "connection", "show"], timeout=3.0)
        if rc == 0 and out:
            for line in out.splitlines():
                parts = line.rsplit(":", 1)
                if len(parts) == 2 and parts[1] == "802-11-wireless" and parts[0]:
                    ssids.append(parts[0])
    if not ssids and shutil.which("iwctl"):
        rc, out, _ = run_cmd(["iwctl", "known-networks", "list"], timeout=3.0)
        if rc == 0 and out:
            for raw in _strip_ansi(out).splitlines():
                line = raw.strip()
                if not line or line.startswith(("Known", "-", "Name")):
                    continue
                cols = re.split(r"\s{2,}", line)
                if cols and cols[0]:
                    ssids.append(cols[0].strip())
    return sorted(set(ssids), key=str.casefold)


def detect_adb_phone_lan_ip() -> tuple[str | None, str]:
    if not shutil.which("adb"):
        return None, "adb no está instalado en PATH"
    rc, out, err = run_cmd(["adb", "devices", "-l"], timeout=4.0)
    if rc != 0:
        return None, err or out or "Error ejecutando adb devices"
    online_serials: list[str] = []
    for line in out.splitlines()[1:]:
        parts = line.split()
        if len(parts) >= 2 and parts[1] == "device":
            online_serials.append(parts[0])
    if not online_serials:
        return None, "No hay ningún teléfono conectado por ADB"

    serial = online_serials[0]
    rc, ip_out, ip_err = run_cmd(["adb", "-s", serial, "shell", "ip", "-4", "-o", "addr", "show", "wlan0"], timeout=4.0)
    if rc != 0:
        return None, ip_err or ip_out or "No se pudo consultar wlan0 en el teléfono"
    m = re.search(r"inet\s+(\d+\.\d+\.\d+\.\d+)/", ip_out)
    if m:
        return m.group(1), f"Detectada IP LAN {m.group(1)} ({serial})"
    return None, f"La interfaz wlan0 del teléfono ({serial}) no tiene IPv4 asignada"


def _is_private_lan_ip(ip_str: str) -> bool:
    try:
        addr = ipaddress.ip_address(ip_str.strip())
    except ValueError:
        return False
    if not isinstance(addr, ipaddress.IPv4Address):
        return False
    return any(
        addr in net
        for net in (
            ipaddress.IPv4Network("10.0.0.0/8"),
            ipaddress.IPv4Network("172.16.0.0/12"),
            ipaddress.IPv4Network("192.168.0.0/16"),
        )
    )


def _check_lan_vpn_route(cfg: dict[str, Any], detected_ip: str | None) -> tuple[str, str, bool]:
    direct_host = str(cfg.get("network", {}).get("direct_host", "")).strip()
    target_ip: str | None = None
    if _is_private_lan_ip(direct_host):
        target_ip = direct_host
    elif detected_ip and _is_private_lan_ip(detected_ip):
        target_ip = detected_ip
    elif shutil.which("ip"):
        rc_gw, gw_out, _ = run_cmd(["ip", "-4", "-o", "route", "show", "default"], timeout=2.5)
        if rc_gw == 0 and gw_out:
            m_gw = re.search(r"\bvia\s+(\d+\.\d+\.\d+\.\d+)\b", gw_out)
            if m_gw and _is_private_lan_ip(m_gw.group(1)):
                target_ip = m_gw.group(1)
    if not target_ip:
        target_ip = "192.168.1.1"

    iface: str | None = None
    vpn_intercepts = False
    if shutil.which("ip"):
        rc_rt, rt_out, _ = run_cmd(["ip", "-o", "route", "get", target_ip], timeout=2.5)
        if rc_rt == 0 and rt_out:
            m_dev = re.search(r"\bdev\s+(\S+)", rt_out)
            if m_dev:
                iface = m_dev.group(1)
                if iface.startswith(("tailscale", "wg", "tun", "tap")) and _is_private_lan_ip(target_ip):
                    vpn_intercepts = True

    exit_node_id = ""
    allow_lan = True
    ts_blocks_lan = False
    if shutil.which("tailscale"):
        rc_ts, ts_out, _ = run_cmd(["tailscale", "debug", "prefs"], timeout=3.0)
        if rc_ts == 0 and ts_out:
            try:
                prefs = json.loads(ts_out)
                if isinstance(prefs, dict):
                    exit_node_id = str(prefs.get("ExitNodeID") or "").strip()
                    allow_lan = bool(prefs.get("ExitNodeAllowLANAccess", False))
                    if exit_node_id and not allow_lan:
                        ts_blocks_lan = True
            except json.JSONDecodeError:
                pass

    if vpn_intercepts or ts_blocks_lan:
        issues: list[str] = []
        if vpn_intercepts and iface:
            issues.append(f"ruta a {target_ip} interceptada por {iface}")
        if ts_blocks_lan:
            issues.append(f"ExitNodeID activo ({exit_node_id}) sin acceso LAN")
        detail = f"{'; '.join(issues)} — ejecuta: sudo tailscale set --exit-node-allow-lan-access=true"
        return ("Ruta LAN / VPN (Tailscale)", detail, False)

    detail = f"ruta a {target_ip} vía {iface}" if iface else f"sin intercepción VPN hacia {target_ip}"
    if shutil.which("tailscale") and exit_node_id:
        detail += " | Tailscale LAN permitida"
    return ("Ruta LAN / VPN (Tailscale)", detail, True)


def _check_firewall_udp(cfg: dict[str, Any]) -> tuple[str, str, bool]:
    port = int(cfg.get("network", {}).get("discovery_port", 55778))
    title = f"Firewall UDP {port}"
    systemd_up = Path("/run/systemd/system").is_dir() and bool(shutil.which("systemctl"))

    ufw_active = False
    fw_active = False
    ufw_status_out = ""
    ufw_status_rc = 1
    if systemd_up:
        rc_ufw, _, _ = run_cmd(["systemctl", "is-active", "ufw"], timeout=2.5)
        ufw_active = rc_ufw == 0
        rc_fwd, _, _ = run_cmd(["systemctl", "is-active", "firewalld"], timeout=2.5)
        fw_active = rc_fwd == 0
    else:
        if shutil.which("ufw"):
            ufw_status_rc, ufw_status_out, _ = run_cmd(["ufw", "status"], timeout=2.5)
            ufw_active = ufw_status_rc == 0 and "Status: active" in ufw_status_out
        if shutil.which("firewall-cmd"):
            rc_f, f_out, _ = run_cmd(["firewall-cmd", "--state"], timeout=2.5)
            fw_active = rc_f == 0 and "running" in f_out

    if ufw_active:
        allowed = False
        if shutil.which("ufw") and systemd_up:
            ufw_status_rc, ufw_status_out, _ = run_cmd(["ufw", "status"], timeout=2.5)
        if ufw_status_rc == 0 and ufw_status_out:
            allowed = any(
                re.search(rf"^{port}(?:/udp)?\b.*\bALLOW\b", line.strip())
                for line in ufw_status_out.splitlines()
            )
        if not allowed:
            rules_file = Path("/etc/ufw/user.rules")
            if rules_file.is_file():
                try:
                    rules_txt = rules_file.read_text(encoding="utf-8", errors="replace")
                    if f"--dport {port}" in rules_txt and "udp" in rules_txt.lower():
                        allowed = True
                except OSError:
                    pass
        if allowed:
            return (title, f"ufw activo con {port}/udp permitido", True)
        return (title, f"ufw activo — ejecuta 'sudo ufw allow {port}/udp' para descubrimiento LAN", False)

    if fw_active:
        allowed = False
        if shutil.which("firewall-cmd"):
            rc_fp, fp_out, _ = run_cmd(["firewall-cmd", "--list-ports"], timeout=2.5)
            if rc_fp == 0 and f"{port}/udp" in fp_out:
                allowed = True
        if not allowed:
            zones_dir = Path("/etc/firewalld/zones")
            if zones_dir.is_dir():
                try:
                    for zf in zones_dir.glob("*.xml"):
                        ztxt = zf.read_text(encoding="utf-8", errors="replace")
                        if f'port="{port}"' in ztxt and 'protocol="udp"' in ztxt:
                            allowed = True
                            break
                except OSError:
                    pass
        if allowed:
            return (title, f"firewalld activo con {port}/udp permitido", True)
        return (title, f"firewalld activo — ejecuta 'sudo firewall-cmd --add-port={port}/udp --permanent && sudo firewall-cmd --reload' para descubrimiento LAN", False)

    return (title, "ufw/firewalld inactivos (descubrimiento LAN UDP sin bloqueo local)", True)


def collect_diagnostics(cfg: dict[str, Any] | None = None) -> tuple[list[tuple[str, str, bool]], str | None]:
    cfg = cfg or load_config_file()
    checks: list[tuple[str, str, bool]] = []
    sock_exists = socket_path().exists()
    systemd_user = has_systemd_user()
    if systemd_user:
        rc_srv, srv_out, _ = run_cmd(["systemctl", "--user", "is-active", SERVICE_NAME], timeout=3.0)
        rc_ena, ena_out, _ = run_cmd(["systemctl", "--user", "is-enabled", SERVICE_NAME], timeout=3.0)
        checks.append(
            (
                "Servicio systemd usuario (controid.service)",
                f"estado={srv_out or 'inactivo'} | arranque={ena_out or 'deshabilitado'}",
                rc_srv == 0,
            )
        )
    else:
        rc_pg, _, _ = run_cmd(["pgrep", "-x", "controidd"], timeout=2.0)
        autostart_on = autostart_desktop_path().is_file()
        daemon_up = rc_pg == 0 or sock_exists
        checks.append(
            (
                "Demonio local controidd (sin systemd)",
                f"proceso={'activo' if daemon_up else 'detenido'} | autostart XDG={'habilitado' if autostart_on else 'deshabilitado'}",
                daemon_up,
            )
        )
    checks.append(("Socket IPC local", f"{socket_path()} ({'disponible' if sock_exists else 'no disponible'})", sock_exists))

    paired_bt = get_paired_bt_devices()
    if Path("/run/systemd/system").is_dir() and shutil.which("systemctl"):
        rc_bt, bt_out, _ = run_cmd(["systemctl", "is-active", "bluetooth.service"], timeout=3.0)
        bt_ok, bt_state = rc_bt == 0, (bt_out or "inactivo")
    else:
        rc_bt, _, _ = run_cmd(["pgrep", "-x", "bluetoothd"], timeout=2.0)
        bt_ok = rc_bt == 0
        bt_state = "activo (bluetoothd)" if bt_ok else "inactivo"
    checks.append(("Bluetooth (BlueZ)", f"servicio={bt_state} | dispositivos emparejados={len(paired_bt)}", bt_ok))

    ssids = get_saved_wifi_ssids()
    nm_running = False
    if Path("/run/systemd/system").is_dir() and shutil.which("systemctl"):
        rc_nm, _, _ = run_cmd(["systemctl", "is-active", "NetworkManager.service"], timeout=3.0)
        nm_running = rc_nm == 0
    if not nm_running and shutil.which("nmcli"):
        rc_nm2, _, _ = run_cmd(["nmcli", "-t", "general", "status"], timeout=2.5)
        nm_running = rc_nm2 == 0
    if nm_running:
        checks.append(("Red Wi-Fi (NetworkManager)", f"activo | perfiles Wi-Fi={len(ssids)}", True))
    else:
        rc_iwd, _, _ = run_cmd(["pgrep", "-x", "iwd"], timeout=2.0)
        if rc_iwd == 0:
            checks.append(("Red Wi-Fi (iwd / iwctl)", f"iwd activo | redes conocidas={len(ssids)}", True))
        else:
            checks.append(("Gestor Wi-Fi (LAN directa disponible)", "Hotspot automático requiere NM/iwd; LAN directa operativa", True))

    uinput = Path("/dev/uinput")
    uinput_rw = uinput.exists() and os.access(uinput, os.W_OK)
    checks.append(
        (
            "/dev/uinput (entrada fallback Linux)",
            "escribible" if uinput_rw else ("sin permiso (ejecuta ./install.sh --setup-uinput)" if uinput.exists() else "no presente"),
            uinput_rw,
        )
    )

    session = detect_session_kind()
    clip_tools = [t for t in ("wl-paste", "xclip", "xsel") if shutil.which(t)]
    checks.append(
        (
            f"Sesión gráfica ({session}) y portapapeles",
            f"herramientas CLI: {', '.join(clip_tools) if clip_tools else 'GTK4/nativo del demonio'}",
            session != "headless",
        )
    )

    for tool, label in (
        ("controid-viewer", "Visor interactivo (controid-viewer)"),
        ("controid-mount", "Servidor FUSE local (controid-mount)"),
        ("fusermount3", "Montaje FUSE3 (fusermount3)"),
        ("mpv", "Visor fallback (mpv)"),
        ("controid", "CLI controid"),
    ):
        found = resolve_controid_bin(tool)
        checks.append((label, found or "No encontrado en PATH", found is not None))

    detected_ip: str | None = None
    if shutil.which("adb"):
        rc_adb, adb_out, _ = run_cmd(["adb", "devices", "-l"], timeout=4.0)
        devs = [l.strip() for l in adb_out.splitlines()[1:] if "\tdevice" in l or " device " in l]
        if devs:
            serial = devs[0].split()[0]
            rc_pid, pid_out, _ = run_cmd(["adb", "-s", serial, "shell", "pidof", "com.controid"], timeout=3.0)
            app_running = rc_pid == 0 and bool(pid_out.strip())
            detected_ip, ip_msg = detect_adb_phone_lan_ip()
            checks.append((f"Android ADB ({serial})", f"app={'activa (pid ' + pid_out.strip() + ')' if app_running else 'detenida'} | {ip_msg}", app_running))
        else:
            checks.append(("Android ADB", "Sin dispositivo ADB activo", False))
    else:
        checks.append(("Android ADB", "adb no instalado (opcional)", False))

    checks.append(_check_lan_vpn_route(cfg, detected_ip))
    checks.append(_check_firewall_udp(cfg))

    return checks, detected_ip


# ---------------------------------------------------------------------------
# Cairo Custom Widgets: SekaiBackdrop & Diamond
# ---------------------------------------------------------------------------


class SekaiBackdropCanvas(Gtk.DrawingArea):
    def __init__(self, theme: SekaiResolvedTheme) -> None:
        super().__init__(hexpand=True, vexpand=True)
        self.theme = theme
        self.set_draw_func(self._draw)

    def set_theme(self, theme: SekaiResolvedTheme) -> None:
        self.theme = theme
        self.queue_draw()

    @staticmethod
    def _draw_sparkle(cr: cairo.Context, cx: float, cy: float, r: float, rgba: tuple[float, float, float, float]) -> None:
        cr.save()
        cr.set_source_rgba(*rgba)
        cr.move_to(cx, cy - r)
        cr.line_to(cx + r * 0.28, cy - r * 0.28)
        cr.line_to(cx + r, cy)
        cr.line_to(cx + r * 0.28, cy + r * 0.28)
        cr.line_to(cx, cy + r)
        cr.line_to(cx - r * 0.28, cy + r * 0.28)
        cr.line_to(cx - r, cy)
        cr.line_to(cx - r * 0.28, cy - r * 0.28)
        cr.close_path()
        cr.fill()
        cr.restore()

    def _draw(self, _area: Gtk.DrawingArea, cr: cairo.Context, w: int, h: int) -> None:
        r, g, b = _hex_to_rgb(self.theme.backdrop_wash)
        cr.set_source_rgb(r, g, b)
        cr.paint()

        # Subtle diagonal ribbons inspired by SekaiBackdrop
        cr.save()
        ar, ag, ab = _hex_to_rgb(self.theme.accent_b)
        alpha_band = 0.06 if self.theme.is_dark else 0.11
        cr.set_source_rgba(ar, ag, ab, alpha_band)
        for idx, offset in enumerate((-0.15, 0.22, 0.62)):
            cr.new_path()
            x0 = w * offset
            band = 64.0 + idx * 14.0
            cr.move_to(x0, 0)
            cr.line_to(x0 + band, 0)
            cr.line_to(x0 + band - h * 0.26, h)
            cr.line_to(x0 - h * 0.26, h)
            cr.close_path()
            cr.fill()
        cr.restore()

        # Crisp micro dot grid
        lr, lg, lb = _hex_to_rgb(self.theme.ink)
        dot_alpha = 0.065 if self.theme.is_dark else 0.075
        cr.set_source_rgba(lr, lg, lb, dot_alpha)
        step = 24
        for y in range(12, h, step):
            for x in range(12, w, step):
                cr.arc(x, y, 1.35, 0, math.tau)
                cr.fill()

        # Corner Sekai sparkles
        sr, sg, sb = _hex_to_rgb(self.theme.accent_a)
        sp_alpha = 0.16 if self.theme.is_dark else 0.24
        self._draw_sparkle(cr, 48, 86, 18, (sr, sg, sb, sp_alpha))
        self._draw_sparkle(cr, w - 58, 128, 22, (ar, ag, ab, sp_alpha))
        self._draw_sparkle(cr, w - 74, h - 72, 16, (sr, sg, sb, sp_alpha))
        self._draw_sparkle(cr, 78, h - 94, 13, (ar, ag, ab, sp_alpha))


class SekaiDiamondIcon(Gtk.DrawingArea):
    def __init__(self, icon_name: str, theme: SekaiResolvedTheme, size: int = 38) -> None:
        super().__init__()
        self.theme = theme
        self.set_size_request(size, size)
        self.icon_name = icon_name
        self.set_draw_func(self._draw)

    def set_theme(self, theme: SekaiResolvedTheme) -> None:
        self.theme = theme
        self.queue_draw()

    def _draw(self, _area: Gtk.DrawingArea, cr: cairo.Context, w: int, h: int) -> None:
        cx, cy = w / 2.0, h / 2.0
        r = min(w, h) * 0.43
        cr.save()
        cr.move_to(cx, cy - r)
        cr.line_to(cx + r, cy)
        cr.line_to(cx, cy + r)
        cr.line_to(cx - r, cy)
        cr.close_path()
        cr.set_source_rgb(*_hex_to_rgb(self.theme.accent_a))
        cr.fill_preserve()
        cr.set_line_width(2.0)
        cr.set_source_rgb(*_hex_to_rgb(self.theme.line))
        cr.stroke()
        cr.restore()


# ---------------------------------------------------------------------------
# Shared SekaiPop Widgets
# ---------------------------------------------------------------------------


class ControlRow(Adw.PreferencesRow):
    """Full-width title/subtitle above wrapped Gtk.FlowBox controls to avoid narrow-pane crushing."""

    def __init__(self, title: str, subtitle: str, widgets: list[Gtk.Widget]) -> None:
        super().__init__(activatable=False, focusable=False)
        outer = Gtk.Box(
            orientation=Gtk.Orientation.VERTICAL,
            spacing=8,
            margin_top=12,
            margin_bottom=12,
            margin_start=12,
            margin_end=12,
        )
        self._title_label = Gtk.Label(label=title, xalign=0.0, wrap=True, wrap_mode=Pango.WrapMode.WORD_CHAR, hexpand=True)
        self._title_label.add_css_class("heading")
        outer.append(self._title_label)

        self._subtitle_label = Gtk.Label(label=subtitle, xalign=0.0, wrap=True, wrap_mode=Pango.WrapMode.WORD_CHAR, hexpand=True)
        self._subtitle_label.add_css_class("caption")
        self._subtitle_label.add_css_class("sekai-muted")
        self._subtitle_label.set_visible(bool(subtitle))
        outer.append(self._subtitle_label)

        flow = Gtk.FlowBox(
            selection_mode=Gtk.SelectionMode.NONE,
            row_spacing=6,
            column_spacing=8,
            homogeneous=False,
            min_children_per_line=1,
            max_children_per_line=6,
            hexpand=True,
        )
        for widget in widgets:
            if isinstance(widget, Gtk.Button) and not widget.has_css_class("suggested-action"):
                widget.add_css_class("sekai-btn")
            flow.append(Gtk.FlowBoxChild(child=widget, focusable=False))
        outer.append(flow)
        self.set_child(outer)

    def set_title(self, title: str) -> None:
        self._title_label.set_text(title)

    def set_subtitle(self, subtitle: str) -> None:
        self._subtitle_label.set_text(subtitle)
        self._subtitle_label.set_visible(bool(subtitle))


# ---------------------------------------------------------------------------
# Reusable Remote Control Pad Controller (Pointer, Scroll, Keyboard, Back)
# ---------------------------------------------------------------------------


class RemoteControlPadController:
    """Binds normalized mouse/scroll/keyboard capture and ordered IPC delivery to a Gtk.DrawingArea."""

    SPECIAL_ANDROID_KEYS: dict[int, int] = {
        Gdk.KEY_Return: 66,
        Gdk.KEY_KP_Enter: 66,
        Gdk.KEY_BackSpace: 67,
        Gdk.KEY_Tab: 61,
        Gdk.KEY_ISO_Left_Tab: 61,
        Gdk.KEY_Left: 21,
        Gdk.KEY_Right: 22,
        Gdk.KEY_Up: 19,
        Gdk.KEY_Down: 20,
        Gdk.KEY_Home: 3,
        Gdk.KEY_End: 123,
        Gdk.KEY_Delete: 112,
    }

    def __init__(
        self,
        pad: Gtk.DrawingArea,
        theme_getter: Callable[[], SekaiResolvedTheme],
        *,
        is_active: Callable[[], bool] | None = None,
        right_click_back: bool = True,
        on_escape: Callable[[], None] | None = None,
        on_state_changed: Callable[[], None] | None = None,
        on_error: Callable[[str], None] | None = None,
        idle_hint: str = "Haz clic aquí para mover cursor y capturar teclado",
        active_hint: str = "Teclado y ratón capturados (Esc para soltar)",
    ) -> None:
        self.pad = pad
        self._theme_getter = theme_getter
        self._is_active = is_active
        self.right_click_back = right_click_back
        self._on_escape = on_escape
        self._on_state_changed = on_state_changed
        self._on_error = on_error
        self.idle_hint = idle_hint
        self.active_hint = active_hint

        self.buttons_mask = 0
        self.last_pos: tuple[int, int] = (32768, 32768)
        self.disconnected_notice: str | None = None
        self.last_action_label: str = "—"

        self._last_motion_ts = 0.0
        self._scroll_accum = 0.0
        self._last_error_toast_ts = 0.0
        self._right_back_consumed = False
        self._stop_flag = threading.Event()
        self.queue: queue.Queue[tuple[str, dict[str, Any]] | None] = queue.Queue(maxsize=128)
        self._worker_thread = threading.Thread(target=self._worker, daemon=True)
        self._worker_thread.start()

        self.pad.set_hexpand(True)
        self.pad.set_can_focus(True)
        self.pad.set_focusable(True)
        self.pad.add_css_class("sekai-touchpad")
        self.pad.set_draw_func(self._draw)
        self.pad.connect("notify::has-focus", self._on_focus_changed)

        motion_ctrl = Gtk.EventControllerMotion()
        motion_ctrl.connect("motion", self._on_motion)
        self.pad.add_controller(motion_ctrl)

        click_ctrl = Gtk.GestureClick(button=0)
        click_ctrl.connect("pressed", self._on_pressed)
        click_ctrl.connect("released", self._on_released)
        click_ctrl.connect("cancel", self._on_cancel)
        self.pad.add_controller(click_ctrl)

        scroll_ctrl = Gtk.EventControllerScroll.new(Gtk.EventControllerScrollFlags.VERTICAL)
        scroll_ctrl.connect("scroll", self._on_scroll)
        self.pad.add_controller(scroll_ctrl)

        key_ctrl = Gtk.EventControllerKey()
        key_ctrl.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        key_ctrl.connect("key-pressed", self._on_key_pressed)
        self.pad.add_controller(key_ctrl)

    def _active(self) -> bool:
        return True if self._is_active is None else bool(self._is_active())

    def _notify_state(self) -> None:
        if self._on_state_changed is not None:
            self._on_state_changed()

    def reset_buttons(self) -> None:
        self.buttons_mask = 0
        self._right_back_consumed = False
        self.last_action_label = "—"
        self._notify_state()
        self.pad.queue_draw()

    def shutdown(self) -> None:
        self._stop_flag.set()
        try:
            self.queue.put_nowait(None)
        except queue.Full:
            pass

    def enqueue(self, method: str, params: dict[str, Any]) -> None:
        if method == "remote.input" and params.get("kind") == "pointer" and params.get("action") == 0:
            if self.queue.qsize() >= 4:
                return
        try:
            self.queue.put_nowait((method, params))
        except queue.Full:
            pass

    def _worker(self) -> None:
        while not self._stop_flag.is_set():
            try:
                item = self.queue.get(timeout=0.5)
            except queue.Empty:
                continue
            if item is None:
                break
            method, params = item
            try:
                ipc_call(method, params, timeout=2.5)
            except Exception as exc:
                now = time.monotonic()
                if (now - self._last_error_toast_ts) >= 3.0:
                    self._last_error_toast_ts = now
                    if self._on_error is not None:
                        self._on_error(str(exc))

    def _normalize_coords(self, x: float, y: float) -> tuple[int, int]:
        w = max(1, self.pad.get_width())
        h = max(1, self.pad.get_height())
        x_norm = max(0, min(65535, int(round((x / w) * 65535.0))))
        y_norm = max(0, min(65535, int(round((y / h) * 65535.0))))
        return x_norm, y_norm

    def _on_focus_changed(self, pad: Gtk.DrawingArea, _pspec: Any) -> None:
        if pad.has_focus():
            pad.add_css_class("sekai-touchpad-active")
        else:
            pad.remove_css_class("sekai-touchpad-active")
        pad.queue_draw()

    def _draw(self, area: Gtk.DrawingArea, cr: cairo.Context, w: int, h: int) -> None:
        theme = self._theme_getter()
        r, g, b = _hex_to_rgb(theme.surface)
        cr.set_source_rgb(r, g, b)
        cr.paint()

        ir, ig, ib = _hex_to_rgb(theme.ink)
        cr.set_source_rgba(ir, ig, ib, 0.08)
        cr.set_line_width(1.0)
        for step_x in range(32, w, 32):
            cr.move_to(step_x, 0)
            cr.line_to(step_x, h)
        for step_y in range(32, h, 32):
            cr.move_to(0, step_y)
            cr.line_to(w, step_y)
        cr.stroke()

        px = (self.last_pos[0] / 65535.0) * max(1, w)
        py = (self.last_pos[1] / 65535.0) * max(1, h)
        ar, ag, ab = _hex_to_rgb(theme.accent_a)

        # Crosshair reticle lines around pointer
        cr.set_source_rgba(ar, ag, ab, 0.22)
        cr.set_line_width(1.0)
        cr.move_to(px, 0)
        cr.line_to(px, h)
        cr.move_to(0, py)
        cr.line_to(w, py)
        cr.stroke()

        halo_r = 18.0 if self.buttons_mask else 13.0
        cr.set_source_rgba(ar, ag, ab, 0.34 if self.buttons_mask else 0.24)
        cr.arc(px, py, halo_r, 0, math.tau)
        cr.fill()
        cr.set_source_rgb(ar, ag, ab)
        cr.arc(px, py, 6.5 if self.buttons_mask else 5.0, 0, math.tau)
        cr.fill()

        cr.select_font_face("Sans", cairo.FONT_SLANT_NORMAL, cairo.FONT_WEIGHT_BOLD)
        if self.disconnected_notice:
            cr.set_font_size(12.5)
            pr, pg, pb = _hex_to_rgb(theme.pink_accent)
            cr.set_source_rgba(pr, pg, pb, 0.95)
            ext_d = cr.text_extents(self.disconnected_notice)
            cr.move_to(max(12.0, (w - ext_d.width) / 2.0), max(22.0, h / 2.0 - 8.0))
            cr.show_text(self.disconnected_notice)

        cr.set_source_rgba(ir, ig, ib, 0.72)
        cr.set_font_size(12.0)
        msg = self.active_hint if area.has_focus() else self.idle_hint
        ext = cr.text_extents(msg)
        y_msg = max(24.0, h / 2.0 + (18.0 if self.disconnected_notice else ext.height / 2.0))
        cr.move_to(max(12.0, (w - ext.width) / 2.0), y_msg)
        cr.show_text(msg)

    def _on_motion(self, _ctrl: Gtk.EventControllerMotion, x: float, y: float) -> None:
        if not self._active():
            return
        now = time.monotonic()
        if (now - self._last_motion_ts) < 0.016:
            return
        self._last_motion_ts = now
        x_norm, y_norm = self._normalize_coords(x, y)
        self.last_pos = (x_norm, y_norm)
        self.enqueue(
            "remote.input",
            {
                "kind": "pointer",
                "action": 0,
                "buttons": self.buttons_mask,
                "x_norm": x_norm,
                "y_norm": y_norm,
                "vscroll": 0,
            },
        )
        self._notify_state()
        self.pad.queue_draw()

    def _on_pressed(self, gesture: Gtk.GestureClick, _n: int, x: float, y: float) -> None:
        self.pad.grab_focus()
        if not self._active():
            return
        gdk_btn = gesture.get_current_button()
        if gdk_btn == 3 and self.right_click_back:
            self._right_back_consumed = True
            self.last_action_label = "Atrás (clic der.)"
            self.enqueue("input.key", {"key": "back"})
            self._notify_state()
            self.pad.queue_draw()
            return
        bit = {1: 1, 3: 2, 2: 4}.get(gdk_btn, 0)
        if bit:
            self.buttons_mask |= bit
            self.last_action_label = {1: "Izq", 2: "Der", 4: "Med"}.get(bit, str(bit))
        x_norm, y_norm = self._normalize_coords(x, y)
        self.last_pos = (x_norm, y_norm)
        self.enqueue(
            "remote.input",
            {
                "kind": "pointer",
                "action": 1,
                "buttons": self.buttons_mask,
                "x_norm": x_norm,
                "y_norm": y_norm,
                "vscroll": 0,
            },
        )
        self._notify_state()
        self.pad.queue_draw()

    def _on_released(self, gesture: Gtk.GestureClick, _n: int, x: float, y: float) -> None:
        if not self._active():
            self.buttons_mask = 0
            self._right_back_consumed = False
            return
        gdk_btn = gesture.get_current_button()
        if gdk_btn == 3 and self._right_back_consumed:
            self._right_back_consumed = False
            self.last_action_label = "—"
            self._notify_state()
            self.pad.queue_draw()
            return
        bit = {1: 1, 3: 2, 2: 4}.get(gdk_btn, 0)
        if bit:
            self.buttons_mask &= ~bit
        self.last_action_label = "—" if self.buttons_mask == 0 else f"Máscara {self.buttons_mask}"
        x_norm, y_norm = self._normalize_coords(x, y)
        self.last_pos = (x_norm, y_norm)
        self.enqueue(
            "remote.input",
            {
                "kind": "pointer",
                "action": 2,
                "buttons": self.buttons_mask,
                "x_norm": x_norm,
                "y_norm": y_norm,
                "vscroll": 0,
            },
        )
        self._notify_state()
        self.pad.queue_draw()

    def _on_cancel(self, _gesture: Gtk.GestureClick, _seq: Any) -> None:
        self.reset_buttons()

    def _on_scroll(self, ctrl: Gtk.EventControllerScroll, _dx: float, dy: float) -> bool:
        if not self._active():
            return False
        if dy == 0.0:
            return True
        if ctrl.get_unit() == Gdk.ScrollUnit.WHEEL:
            step = max(-127, min(127, int(round(-dy)) or (-1 if dy > 0 else 1)))
        else:
            self._scroll_accum += -dy
            if abs(self._scroll_accum) < 1.0:
                return True
            step = max(-127, min(127, int(self._scroll_accum)))
            self._scroll_accum -= step
        x_norm, y_norm = self.last_pos
        self.enqueue(
            "remote.input",
            {
                "kind": "pointer",
                "action": 3,
                "buttons": self.buttons_mask,
                "x_norm": x_norm,
                "y_norm": y_norm,
                "vscroll": step,
            },
        )
        return True

    def _on_key_pressed(
        self,
        _ctrl: Gtk.EventControllerKey,
        keyval: int,
        _keycode: int,
        state: Gdk.ModifierType,
    ) -> bool:
        if keyval == Gdk.KEY_Escape:
            if self._on_escape is not None:
                self._on_escape()
            return True
        if not self._active():
            return False

        meta = 0
        if state & Gdk.ModifierType.SHIFT_MASK:
            meta |= 1
        if state & Gdk.ModifierType.ALT_MASK:
            meta |= 2
        if state & Gdk.ModifierType.CONTROL_MASK:
            meta |= 4096

        if keyval in self.SPECIAL_ANDROID_KEYS:
            kc = self.SPECIAL_ANDROID_KEYS[keyval]
            self.enqueue("remote.input", {"kind": "key", "action": 0, "keycode": kc, "metastate": meta, "repeat": 0})
            self.enqueue("remote.input", {"kind": "key", "action": 1, "keycode": kc, "metastate": meta, "repeat": 0})
            return True

        uni = Gdk.keyval_to_unicode(keyval)
        if (state & (Gdk.ModifierType.CONTROL_MASK | Gdk.ModifierType.ALT_MASK)) and 0 < uni < 128:
            ch_up = chr(uni).upper()
            if "A" <= ch_up <= "Z":
                kc = 29 + (ord(ch_up) - ord("A"))
                self.enqueue("remote.input", {"kind": "key", "action": 0, "keycode": kc, "metastate": meta, "repeat": 0})
                self.enqueue("remote.input", {"kind": "key", "action": 1, "keycode": kc, "metastate": meta, "repeat": 0})
                return True

        if uni >= 32 and uni != 127:
            self.enqueue("remote.type", {"text": chr(uni)})
            return True
        return False


# ---------------------------------------------------------------------------
# Main Controid Control Center Window
# ---------------------------------------------------------------------------


class ControidWindow(Adw.ApplicationWindow):
    def __init__(self, app: Adw.Application, initial_tab: Optional[str] = None) -> None:
        super().__init__(application=app, title="Controid — Centro de Control")
        self.set_icon_name("controid")
        self.set_size_request(360, 520)
        self.set_default_size(980, 730)
        self.add_css_class("sekai-window")

        self.gui_prefs = load_gui_prefs()
        self.theme = resolve_sekai_theme(self.gui_prefs["palette_id"], bool(self.gui_prefs["dark_mode"]))
        self.css_provider = Gtk.CssProvider()
        Gtk.StyleContext.add_provider_for_display(
            Gdk.Display.get_default(),
            self.css_provider,
            Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION,
        )

        self.daemon_online = False
        self.telemetry: dict[str, Any] = {
            "state": "idle",
            "battery": None,
            "charging": False,
            "tethering": False,
            "hid_connected": False,
            "transport": "none",
            "peer_ip": None,
            "encrypted": False,
        }
        self.files_status: dict[str, Any] = {"mounted": False, "mount_point": str(Path.home() / "Controid"), "connected": False, "error": None}
        self.last_error: str | None = None
        self.stream_active = False
        self.stream_resolution: str | None = None
        self.config_data = default_config()
        self.discovered_devices: list[dict[str, Any]] = []
        self.continuity_notifications: list[dict[str, Any]] = []
        self._reply_drafts: dict[str, str] = {}
        self.handoff_history: list[dict[str, Any]] = []
        self.phone_media: dict[str, Any] = {
            "playing": False,
            "title": "",
            "artist": "",
            "album": "",
            "app": "",
            "volume_pct": 0,
            "muted": False,
        }
        self.find_phone_active = False
        self.file_transfers: list[dict[str, Any]] = []
        self.event_log_lines: list[str] = []
        self._stop_flag = threading.Event()
        self._suppress_settings_dirty = False
        self._immersive_mode = False
        self._is_narrow = False

        self._theme_drawings: list[Any] = []

        # Root Overlay: SekaiBackdropCanvas underneath ToolbarView
        self.root_overlay = Gtk.Overlay()
        self.root_overlay.add_css_class("sekai-root")
        self.backdrop = SekaiBackdropCanvas(self.theme)
        self.root_overlay.set_child(self.backdrop)

        self.toast_overlay = Adw.ToastOverlay()
        self.toolbar_view = Adw.ToolbarView()
        self.toolbar_view.set_top_bar_style(Adw.ToolbarStyle.FLAT)
        self.toolbar_view.set_bottom_bar_style(Adw.ToolbarStyle.FLAT)
        self.toast_overlay.set_child(self.toolbar_view)
        self.root_overlay.add_overlay(self.toast_overlay)
        self.set_content(self.root_overlay)

        self.header = Adw.HeaderBar()
        self.header.add_css_class("sekai-headerbar")
        self.view_stack = Adw.ViewStack()
        self.view_switcher = Adw.ViewSwitcher(stack=self.view_stack, policy=Adw.ViewSwitcherPolicy.WIDE)
        self.window_title = Adw.WindowTitle(title="Controid", subtitle="SekaiPop")
        self.header.set_title_widget(self.view_switcher)

        self.header_badge = Gtk.Label(label="◆ Iniciando")
        self.header_badge.add_css_class("sekai-chip")
        self.header.pack_end(self.header_badge)

        self.btn_fullscreen = Gtk.Button(icon_name="view-fullscreen-symbolic", tooltip_text="Pantalla completa integrada")
        self.btn_fullscreen.add_css_class("sekai-icon-btn")
        self.btn_fullscreen.connect("clicked", lambda _b: self._toggle_immersive())
        self.header.pack_end(self.btn_fullscreen)

        self.btn_theme = Gtk.MenuButton(icon_name="applications-graphics-symbolic", tooltip_text="Estilo y paleta SekaiPop")
        self.btn_theme.add_css_class("sekai-icon-btn")
        self.btn_theme.set_popover(self._build_theme_popover())
        self.header.pack_end(self.btn_theme)

        self.toolbar_view.add_top_bar(self.header)

        self.switcher_bar = Adw.ViewSwitcherBar(stack=self.view_stack, reveal=False)
        self.switcher_bar.add_css_class("sekai-bottom-bar")
        self.toolbar_view.add_bottom_bar(self.switcher_bar)

        bp = Adw.Breakpoint.new(Adw.BreakpointCondition.parse("max-width: 780sp"))
        bp.connect("apply", lambda _b: self._on_breakpoint_change(True))
        bp.connect("unapply", lambda _b: self._on_breakpoint_change(False))
        bp.add_setter(self.switcher_bar, "reveal", True)
        bp.add_setter(self.header, "title-widget", self.window_title)
        self.add_breakpoint(bp)

        self.error_banner = Adw.Banner(title="")
        self.error_banner.set_button_label("Limpiar")
        self.error_banner.connect("button-clicked", lambda _b: self._clear_error_banner())

        main_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=0)
        main_box.append(self.error_banner)
        self.view_stack.set_vexpand(True)
        main_box.append(self.view_stack)
        self.toolbar_view.set_content(main_box)

        self._build_panel_tab()
        self._build_clipboard_tab()
        self._build_continuity_tab()
        self._build_settings_tab()
        self._build_diagnostics_tab()

        self._apply_sekai_theme()
        self.view_stack.connect("notify::visible-child-name", lambda _s, _p: self._sync_chrome_visibility())
        self.connect("close-request", self._on_close_request)
        if initial_tab:
            self.view_stack.set_visible_child_name(initial_tab)
        GLib.idle_add(lambda: (self.set_focus(None), False)[1])

        key_ctrl = Gtk.EventControllerKey()
        key_ctrl.connect("key-pressed", self._on_key_pressed)
        self.add_controller(key_ctrl)

        self._load_config_async()
        self._refresh_status_once()
        self._refresh_continuity_once()
        self._refresh_systemd_status()
        self._refresh_diagnostics()
        self._refresh_journal()
        self._load_paired_devices_initial()

        self._event_thread = threading.Thread(target=self._ipc_event_loop, daemon=True)
        self._event_thread.start()

        GLib.timeout_add_seconds(5, self._periodic_poll)

    # ------------------------------------------------------------------ Theme & Chrome

    def _on_breakpoint_change(self, narrow: bool) -> None:
        self._is_narrow = narrow
        if hasattr(self, "stat_flow"):
            self.stat_flow.set_max_children_per_line(3 if narrow else 5)

    def _on_key_pressed(self, _ctrl: Gtk.EventControllerKey, keyval: int, _keycode: int, _state: Gdk.ModifierType) -> bool:
        if keyval == Gdk.KEY_F11:
            self._toggle_immersive()
            return True
        if keyval == Gdk.KEY_Escape and self._immersive_mode:
            self._toggle_immersive()
            return True
        return False

    def _toggle_immersive(self) -> None:
        self._immersive_mode = not self._immersive_mode
        self._sync_chrome_visibility()

    def _sync_chrome_visibility(self) -> None:
        imm = self._immersive_mode
        self.toolbar_view.set_reveal_top_bars(not imm)
        self.toolbar_view.set_reveal_bottom_bars(not imm)
        if hasattr(self, "panel_floating_pill"):
            self.panel_floating_pill.set_visible(imm)
        self.btn_fullscreen.set_icon_name("view-restore-symbolic" if imm else "view-fullscreen-symbolic")

    def _build_theme_popover(self) -> Gtk.Popover:
        pop = Gtk.Popover()
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8, margin_top=10, margin_bottom=10, margin_start=10, margin_end=10)

        hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=12)
        lbl = Gtk.Label(label="Modo oscuro", xalign=0.0, hexpand=True)
        lbl.add_css_class("heading")
        self.switch_dark_theme = Gtk.Switch(active=bool(self.gui_prefs["dark_mode"]), valign=Gtk.Align.CENTER)
        self.switch_dark_theme.connect("notify::active", self._on_dark_toggled)
        hdr.append(lbl)
        hdr.append(self.switch_dark_theme)
        box.append(hdr)

        sep = Gtk.Separator()
        box.append(sep)

        sub = Gtk.Label(label="Paleta SekaiPop", xalign=0.0)
        sub.add_css_class("caption")
        sub.add_css_class("sekai-muted")
        box.append(sub)

        self._palette_buttons: dict[str, Gtk.Button] = {}
        for pal in SEKAI_PALETTES:
            row_btn = Gtk.Button()
            row_btn.add_css_class("sekai-btn")
            row_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
            swatch = Gtk.DrawingArea()
            swatch.set_size_request(18, 18)

            def draw_sw(_a: Gtk.DrawingArea, cr: cairo.Context, w: int, h: int, p: SekaiUnitPalette = pal) -> None:
                cr.arc(w / 2.0, h / 2.0, min(w, h) * 0.42, 0, math.tau)
                cr.set_source_rgb(*_hex_to_rgb(p.accent_a))
                cr.fill_preserve()
                cr.set_line_width(2.0)
                cr.set_source_rgb(*_hex_to_rgb(p.border))
                cr.stroke()

            swatch.set_draw_func(draw_sw)
            row_box.append(swatch)
            row_box.append(Gtk.Label(label=pal.name, xalign=0.0, hexpand=True))
            row_btn.set_child(row_box)
            row_btn.connect("clicked", lambda _b, pid=pal.id, p_ref=pop: (self._select_palette(pid), p_ref.popdown()))
            self._palette_buttons[pal.id] = row_btn
            box.append(row_btn)

        pop.set_child(box)
        return pop

    def _on_dark_toggled(self, sw: Gtk.Switch, _pspec: Any) -> None:
        self.gui_prefs["dark_mode"] = bool(sw.get_active())
        save_gui_prefs(self.gui_prefs)
        self._apply_sekai_theme()

    def _select_palette(self, palette_id: str) -> None:
        self.gui_prefs["palette_id"] = palette_id
        save_gui_prefs(self.gui_prefs)
        self._apply_sekai_theme()

    def _apply_sekai_theme(self) -> None:
        self.theme, self.css_provider = apply_sekai_css(self.css_provider, self.gui_prefs)
        self.backdrop.set_theme(self.theme)
        for widget in self._theme_drawings:
            widget.set_theme(self.theme)
        if hasattr(self, "_palette_buttons"):
            for pid, btn in self._palette_buttons.items():
                if pid == self.theme.palette.id:
                    btn.add_css_class("sekai-active")
                else:
                    btn.remove_css_class("sekai-active")
        if hasattr(self, "remote_pad"):
            self.remote_pad.queue_draw()

    def _make_hero(self, icon_name: str, title: str, subtitle: str, right_widget: Gtk.Widget | None = None) -> tuple[Gtk.Box, Gtk.Label]:
        hero = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=12, margin_bottom=10)
        hero.add_css_class("sekai-hero")

        badge_overlay = Gtk.Overlay(valign=Gtk.Align.CENTER)
        diamond = SekaiDiamondIcon(icon_name, self.theme, size=40)
        self._theme_drawings.append(diamond)
        badge_overlay.set_child(diamond)
        ic = Gtk.Image.new_from_icon_name(icon_name)
        ic.set_pixel_size(16)
        ic.set_halign(Gtk.Align.CENTER)
        ic.set_valign(Gtk.Align.CENTER)
        ic.add_css_class("sekai-diamond-ic")
        badge_overlay.add_overlay(ic)
        hero.append(badge_overlay)

        tbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, hexpand=True, valign=Gtk.Align.CENTER)
        tl = Gtk.Label(label=title, xalign=0.0)
        tl.add_css_class("title-3")
        sl = Gtk.Label(label=subtitle, xalign=0.0, wrap=True, wrap_mode=Pango.WrapMode.WORD_CHAR)
        sl.add_css_class("caption")
        sl.add_css_class("sekai-muted")
        tbox.append(tl)
        tbox.append(sl)
        hero.append(tbox)

        if right_widget is not None:
            right_widget.set_valign(Gtk.Align.CENTER)
            hero.append(right_widget)
        return hero, sl

    def _make_control_row(self, title: str, subtitle: str, widgets: list[Gtk.Widget]) -> ControlRow:
        return ControlRow(title, subtitle, widgets)

    # ------------------------------------------------------------------ Tabs

    def _build_panel_tab(self) -> None:
        overlay = Gtk.Overlay()
        page = Adw.PreferencesPage()
        page.set_title("Panel")

        hero_chip = Gtk.Label(label="En espera")
        hero_chip.add_css_class("sekai-chip-accent")
        hero, self.panel_hero_sub = self._make_hero(
            "network-wireless-symbolic",
            "Panel Controid",
            "Enlace Linux ↔ Android, pantalla, HID y almacenamiento FUSE",
            hero_chip,
        )
        self.panel_hero_chip = hero_chip

        top_group = Adw.PreferencesGroup()
        top_group.add(hero)

        # Quick stat tiles row matching Android Dashboard
        self.stat_flow = Gtk.FlowBox(
            selection_mode=Gtk.SelectionMode.NONE,
            row_spacing=8,
            column_spacing=8,
            min_children_per_line=2,
            max_children_per_line=5,
            homogeneous=True,
            margin_bottom=10,
        )
        stat_flow = self.stat_flow
        self.stat_vals: dict[str, Gtk.Label] = {}
        for key, label in (
            ("link", "ENLACE"),
            ("battery", "BATERÍA"),
            ("hid", "ENTRADA HID"),
            ("stream", "PANTALLA"),
            ("files", "DISCO FUSE"),
        ):
            card = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=3)
            card.add_css_class("sekai-stat-card")
            t_lbl = Gtk.Label(label=label, xalign=0.0)
            t_lbl.add_css_class("sekai-stat-title")
            v_lbl = Gtk.Label(label="—", xalign=0.0, ellipsize=Pango.EllipsizeMode.END)
            v_lbl.add_css_class("sekai-stat-val")
            card.append(t_lbl)
            card.append(v_lbl)
            self.stat_vals[key] = v_lbl
            stat_flow.append(Gtk.FlowBoxChild(child=card, focusable=False))
        top_group.add(stat_flow)
        page.add(top_group)

        # Detailed status & telemetry group
        status_group = Adw.PreferencesGroup(title="Estado detallado", description="Telemetría en tiempo real de controidd")
        self.row_link_state = Adw.ActionRow(title="Estado de conexión", subtitle="Comprobando…")
        self.row_battery = Adw.ActionRow(title="Batería del teléfono", subtitle="No disponible")
        self.row_hid = Adw.ActionRow(title="Control HID (Teclado / Ratón BT)", subtitle="Desconectado")
        self.row_stream = Adw.ActionRow(title="Transmisión de pantalla", subtitle="Inactiva")
        self.row_endpoint = Adw.ActionRow(title="Destino configurado", subtitle="Sin configurar")
        for r in (self.row_link_state, self.row_battery, self.row_hid, self.row_stream, self.row_endpoint):
            status_group.add(r)
        page.add(status_group)

        # Quick controls group
        actions_group = Adw.PreferencesGroup(
            title="Control de conexión y pantalla",
            description="Usa Wi-Fi LAN directa o activa el Hotspot móvil vía Bluetooth LE",
        )
        self.btn_connect = Gtk.Button(label="Conectar")
        self.btn_connect.add_css_class("suggested-action")
        self.btn_connect.connect("clicked", lambda _b: self._send_ipc_action("connection.resume", timeout=30.0))
        self.btn_disconnect = Gtk.Button(label="Desconectar")
        self.btn_disconnect.connect("clicked", lambda _b: self._send_ipc_action("connection.disconnect", timeout=15.0))
        actions_group.add(self._make_control_row("Enlace Controid", "Sesión TCP autenticada con Ed25519", [self.btn_connect, self.btn_disconnect]))

        self.btn_hs_on = Gtk.Button(label="Activar Hotspot")
        self.btn_hs_on.connect("clicked", lambda _b: self._send_ipc_action("hotspot.enable", timeout=30.0))
        self.btn_hs_off = Gtk.Button(label="Apagar Hotspot")
        self.btn_hs_off.connect("clicked", lambda _b: self._send_ipc_action("hotspot.disable", timeout=15.0))
        actions_group.add(self._make_control_row("Hotspot Wi-Fi móvil (BLE)", "Enciende o apaga el punto de acceso Android (Shizuku)", [self.btn_hs_on, self.btn_hs_off]))

        self.btn_stream_start = Gtk.Button(label="Iniciar pantalla")
        self.btn_stream_start.add_css_class("suggested-action")
        self.btn_stream_start.connect("clicked", lambda _b: self._start_stream())
        self.btn_stream_stop = Gtk.Button(label="Detener pantalla")
        self.btn_stream_stop.connect("clicked", lambda _b: self._send_ipc_action("stream.stop", timeout=10.0))
        actions_group.add(self._make_control_row("Duplicar pantalla (controid-viewer)", "Captura hardware H.264/H.265 interactiva", [self.btn_stream_start, self.btn_stream_stop]))

        self.nav_buttons = []
        for label, key_name in (("Atrás", "back"), ("Inicio", "home"), ("Recientes", "recents"), ("Encender", "power")):
            nav_btn = Gtk.Button(label=label)
            nav_btn.connect("clicked", lambda _b, k=key_name: self._send_ipc_action("input.key", {"key": k}, timeout=5.0))
            self.nav_buttons.append(nav_btn)
        actions_group.add(self._make_control_row("Navegación rápida Android", "Envía eventos del sistema al móvil", self.nav_buttons))

        btn_panel_hud = Gtk.Button(label="Control Universal")
        btn_panel_hud.connect("clicked", lambda _b: self._launch_universal_control_hud())
        actions_group.add(
            self._make_control_row(
                "Control Universal (HUD flotante)",
                "Abre el panel táctil y teclado independiente (controid-gui --control)",
                [btn_panel_hud],
            )
        )
        page.add(actions_group)

        # FUSE files
        files_group = Adw.PreferencesGroup(title="Almacenamiento del teléfono (FUSE)")
        self.btn_files_mount = Gtk.Button(label="Montar carpeta")
        self.btn_files_mount.add_css_class("suggested-action")
        self.btn_files_mount.connect("clicked", lambda _b: self._send_ipc_action("files.mount", timeout=15.0))
        self.btn_files_unmount = Gtk.Button(label="Desmontar")
        self.btn_files_unmount.connect("clicked", lambda _b: self._send_ipc_action("files.unmount", timeout=15.0))
        self.btn_files_open = Gtk.Button(label="Abrir carpeta")
        self.btn_files_open.connect("clicked", lambda _b: self._open_mount_folder())
        self.row_files = self._make_control_row("Carpeta remota Android", f"Desmontado ({Path.home() / 'Controid'})", [self.btn_files_mount, self.btn_files_unmount, self.btn_files_open])
        files_group.add(self.row_files)
        page.add(files_group)

        # Systemd + tray
        sys_group = Adw.PreferencesGroup(title="Servicio y Bandeja")
        sys_buttons: list[Gtk.Widget] = []
        for label, action in (("Iniciar", "start"), ("Reiniciar", "restart"), ("Detener", "stop"), ("Autoarranque", "enable")):
            btn = Gtk.Button(label=label)
            btn.connect("clicked", lambda _b, a=action: self._run_systemd_action(a))
            sys_buttons.append(btn)
        self.row_systemd = self._make_control_row("controid.service" if has_systemd_user() else "controidd", "Consultando estado…", sys_buttons)
        sys_group.add(self.row_systemd)

        tray_btn = Gtk.Button(label="Iniciar bandeja")
        tray_btn.connect("clicked", lambda _b: self._launch_tray())
        self.row_tray = self._make_control_row("Bandeja SNI (controid-tray)", "Acceso desde Waybar, KDE, XFCE", [tray_btn])
        sys_group.add(self.row_tray)
        page.add(sys_group)

        self.panel_floating_pill = self._make_floating_exit_pill()
        overlay.set_child(page)
        overlay.add_overlay(self.panel_floating_pill)

        sp = self.view_stack.add_titled(overlay, "panel", "Panel")
        sp.set_icon_name("network-wireless-symbolic")

    def _make_floating_exit_pill(self) -> Gtk.Box:
        pill = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6, halign=Gtk.Align.END, valign=Gtk.Align.START, margin_top=10, margin_end=14)
        pill.add_css_class("sekai-floating-pill")
        btn_exit = Gtk.Button(icon_name="view-restore-symbolic", tooltip_text="Salir de pantalla completa")
        btn_exit.add_css_class("sekai-icon-btn")
        btn_exit.connect("clicked", lambda _b: self._toggle_immersive())
        pill.append(btn_exit)
        pill.set_visible(False)
        return pill

    def _build_clipboard_tab(self) -> None:
        page = Adw.PreferencesPage()
        page.set_title("Clip")

        hero, _ = self._make_hero(
            "edit-paste-symbolic",
            "Portapapeles Universal",
            "Sincronización bidireccional cifrada (texto, HTML, URIs e imágenes)",
        )
        top_g = Adw.PreferencesGroup()
        top_g.add(hero)
        page.add(top_g)

        send_group = Adw.PreferencesGroup(title="Enviar a Android")
        text_frame = Gtk.Frame()
        text_frame.add_css_class("sekai-frame")
        scroll = Gtk.ScrolledWindow(min_content_height=130, max_content_height=220)
        self.clip_text_view = Gtk.TextView(wrap_mode=Gtk.WrapMode.WORD_CHAR)
        self.clip_text_view.set_top_margin(8)
        self.clip_text_view.set_bottom_margin(8)
        self.clip_text_view.set_left_margin(10)
        self.clip_text_view.set_right_margin(10)
        scroll.set_child(self.clip_text_view)
        text_frame.set_child(scroll)
        send_group.add(text_frame)

        self.clip_mime_dropdown = Gtk.DropDown.new_from_strings(["text/plain", "text/html", "text/uri-list"])
        btn_paste = Gtk.Button(label="Pegar del PC")
        btn_paste.connect("clicked", lambda _b: self._paste_local_clipboard())
        btn_send = Gtk.Button(label="Enviar al móvil")
        btn_send.add_css_class("suggested-action")
        btn_send.connect("clicked", lambda _b: self._send_clipboard_text())
        send_group.add(self._make_control_row("Formato y envío", "Elige MIME y envía al teléfono", [self.clip_mime_dropdown, btn_paste, btn_send]))
        page.add(send_group)

        hist_group = Adw.PreferencesGroup(title="Historial de transferencias")
        clear_btn = Gtk.Button(label="Limpiar historial")
        clear_btn.add_css_class("sekai-btn")
        clear_btn.connect("clicked", lambda _b: self._clear_clipboard_history())
        hist_group.set_header_suffix(clear_btn)

        self.clip_history_list = Gtk.ListBox()
        self.clip_history_list.add_css_class("boxed-list")
        self.clip_history_list.set_selection_mode(Gtk.SelectionMode.NONE)
        self.clip_empty_row = Adw.ActionRow(title="Sin transferencias registradas aún", subtitle="Aparecerán aquí al enviar o recibir contenido")
        self.clip_history_list.append(self.clip_empty_row)
        hist_group.add(self.clip_history_list)
        page.add(hist_group)

        sp = self.view_stack.add_titled(page, "clipboard", "Clip")
        sp.set_icon_name("edit-paste-symbolic")

    def _build_continuity_tab(self) -> None:
        page = Adw.PreferencesPage()
        page.set_title("Continuidad")

        hero, self.continuity_hero_sub = self._make_hero(
            "mail-send-symbolic",
            "Continuidad PC ↔ Móvil",
            "Notificaciones interactivas, Handoff de enlaces, multimedia y timbre remoto",
        )
        top_g = Adw.PreferencesGroup()
        top_g.add(hero)
        page.add(top_g)

        notif_group = Adw.PreferencesGroup(title="Notificaciones del móvil")
        btn_refresh_notif = Gtk.Button(label="Actualizar")
        btn_refresh_notif.add_css_class("sekai-btn")
        btn_refresh_notif.connect("clicked", lambda _b: self._refresh_continuity_once())
        notif_group.set_header_suffix(btn_refresh_notif)

        self.notif_list = Gtk.ListBox()
        self.notif_list.add_css_class("boxed-list")
        self.notif_list.set_selection_mode(Gtk.SelectionMode.NONE)
        notif_group.add(self.notif_list)
        page.add(notif_group)

        handoff_group = Adw.PreferencesGroup(title="Handoff (Enlaces PC ↔ Móvil)")
        self.entry_handoff_url = Adw.EntryRow(title="URL para abrir en el móvil")
        self.btn_handoff_send = Gtk.Button(label="Abrir en móvil", valign=Gtk.Align.CENTER)
        self.btn_handoff_send.add_css_class("suggested-action")
        self.btn_handoff_send.connect("clicked", lambda _b: self._send_handoff_url())
        self.entry_handoff_url.add_suffix(self.btn_handoff_send)
        self.entry_handoff_url.connect("entry-activated", lambda _r: self._send_handoff_url())
        handoff_group.add(self.entry_handoff_url)

        self.handoff_list = Gtk.ListBox()
        self.handoff_list.add_css_class("boxed-list")
        self.handoff_list.set_selection_mode(Gtk.SelectionMode.NONE)
        handoff_group.add(self.handoff_list)
        page.add(handoff_group)

        media_group = Adw.PreferencesGroup(title="Multimedia del móvil y Buscar móvil")
        self.row_phone_media = Adw.ActionRow(
            title="Sin reproducción activa",
            subtitle="Conecta Android para ver reproducción y volumen remoto",
        )
        media_group.add(self.row_phone_media)

        self.media_control_buttons: list[Gtk.Button] = []
        self.btn_media_play_pause: Gtk.Button | None = None
        self.btn_media_mute: Gtk.Button | None = None
        for label, action in (
            ("Anterior", "prev"),
            ("Reproducir / Pausar", "play_pause"),
            ("Siguiente", "next"),
            ("Vol −", "volume_down"),
            ("Vol +", "volume_up"),
            ("Silenciar", "mute"),
        ):
            btn = Gtk.Button(label=label)
            if action == "play_pause":
                btn.add_css_class("suggested-action")
                self.btn_media_play_pause = btn
            elif action == "mute":
                self.btn_media_mute = btn
            btn.connect("clicked", lambda _b, act=action: self._send_phone_media_control(act))
            self.media_control_buttons.append(btn)
        media_group.add(
            self._make_control_row(
                "Controles multimedia",
                "Controla reproducción y volumen del teléfono",
                self.media_control_buttons,
            )
        )

        self.btn_find_phone = Gtk.Button(label="Hacer sonar móvil")
        self.btn_find_phone.add_css_class("suggested-action")
        self.btn_find_phone.connect("clicked", lambda _b: self._toggle_find_phone())
        self.row_find_phone = self._make_control_row(
            "Buscar móvil",
            "Hace sonar el teléfono al máximo volumen durante 15 s",
            [self.btn_find_phone],
        )
        media_group.add(self.row_find_phone)
        page.add(media_group)

        sp = self.view_stack.add_titled(page, "continuity", "Continuidad")
        sp.set_icon_name("mail-send-symbolic")

        fileshare_group = Adw.PreferencesGroup(title="Archivos rápidos (AirDrop PC ↔ Móvil)")
        btn_open_dl = Gtk.Button(label="Descargas")
        btn_open_dl.add_css_class("sekai-btn")
        btn_open_dl.connect("clicked", lambda _b: self._open_downloads_dir())
        fileshare_group.set_header_suffix(btn_open_dl)

        self.file_drop_box = Gtk.Box(
            orientation=Gtk.Orientation.HORIZONTAL,
            spacing=12,
            margin_bottom=8,
        )
        self.file_drop_box.add_css_class("sekai-card")
        self.file_drop_box.add_css_class("sekai-tile")
        self.file_drop_box.add_css_class("sekai-drop-zone")
        drop_icon = Gtk.Image.new_from_icon_name("document-send-symbolic")
        drop_icon.set_pixel_size(24)
        drop_icon.set_valign(Gtk.Align.CENTER)
        self.file_drop_box.append(drop_icon)

        drop_tbox = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=2, hexpand=True, valign=Gtk.Align.CENTER)
        drop_title = Gtk.Label(label="Arrastra archivos aquí para enviar al móvil", xalign=0.0, wrap=True, wrap_mode=Pango.WrapMode.WORD_CHAR)
        drop_title.add_css_class("heading")
        self.drop_sub_label = Gtk.Label(label="Envío directo PC ↔ Android (soporta múltiples archivos)", xalign=0.0, wrap=True, wrap_mode=Pango.WrapMode.WORD_CHAR)
        self.drop_sub_label.add_css_class("caption")
        self.drop_sub_label.add_css_class("sekai-muted")
        drop_tbox.append(drop_title)
        drop_tbox.append(self.drop_sub_label)
        self.file_drop_box.append(drop_tbox)

        self.btn_file_send = Gtk.Button(label="Enviar archivo...", valign=Gtk.Align.CENTER)
        self.btn_file_send.add_css_class("suggested-action")
        self.btn_file_send.connect("clicked", lambda _b: self._choose_files_to_send())
        self.file_drop_box.append(self.btn_file_send)

        drop_target = Gtk.DropTarget.new(Gdk.FileList, Gdk.DragAction.COPY)
        drop_target.set_gtypes([Gdk.FileList, Gio.File])
        drop_target.connect("enter", lambda _dt, _x, _y: (self.file_drop_box.add_css_class("sekai-drop-active"), Gdk.DragAction.COPY)[1])
        drop_target.connect("leave", lambda _dt: self.file_drop_box.remove_css_class("sekai-drop-active"))
        drop_target.connect("drop", self._on_files_dropped)
        self.file_drop_box.add_controller(drop_target)
        fileshare_group.add(self.file_drop_box)

        self.transfers_list = Gtk.ListBox()
        self.transfers_list.add_css_class("boxed-list")
        self.transfers_list.set_selection_mode(Gtk.SelectionMode.NONE)
        fileshare_group.add(self.transfers_list)
        page.add(fileshare_group)

        remote_group = Adw.PreferencesGroup(title="Control Universal (Ratón y teclado en el móvil)")
        self.entry_remote_text = Adw.EntryRow(title="Enviar texto rápido al móvil")
        self.btn_remote_type = Gtk.Button(label="Enviar texto", valign=Gtk.Align.CENTER)
        self.btn_remote_type.add_css_class("suggested-action")
        self.btn_remote_type.connect("clicked", lambda _b: self._send_remote_type())
        self.entry_remote_text.add_suffix(self.btn_remote_type)
        self.entry_remote_text.connect("entry-activated", lambda _r: self._send_remote_type())
        remote_group.add(self.entry_remote_text)

        self.btn_remote_pad_toggle = Gtk.ToggleButton(label="Controlar puntero y teclado")
        self.btn_remote_pad_toggle.add_css_class("sekai-btn")
        self.btn_remote_pad_toggle.connect("toggled", self._on_remote_pad_toggled)
        btn_open_hud = Gtk.Button(label="Abrir HUD flotante")
        btn_open_hud.add_css_class("sekai-btn")
        btn_open_hud.connect("clicked", lambda _b: self._launch_universal_control_hud())
        remote_group.add(
            self._make_control_row(
                "Panel táctil y teclado en vivo",
                "Mueve el cursor, haz clic, desplázate o escribe en tiempo real",
                [self.btn_remote_pad_toggle, btn_open_hud],
            )
        )

        self.remote_pad_revealer = Gtk.Revealer(
            transition_type=Gtk.RevealerTransitionType.SLIDE_DOWN,
            reveal_child=False,
        )
        pad_box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6, margin_top=6)
        self.remote_pad = Gtk.DrawingArea()
        self.remote_pad.set_size_request(-1, 190)
        self.remote_pad_controller = RemoteControlPadController(
            self.remote_pad,
            lambda: self.theme,
            is_active=lambda: self.btn_remote_pad_toggle.get_active(),
            right_click_back=True,
            on_escape=lambda: (self.set_focus(None), self.remote_pad.queue_draw()),
            on_error=lambda err: self._toast(f"Error de control remoto: {err}"),
        )

        pad_box.append(self.remote_pad)
        pad_hint = Gtk.Label(
            label="Haz clic en el panel para capturar teclado • Esc suelta el foco • Clic der.: Atrás • Rueda: Scroll",
            xalign=0.0,
            wrap=True,
            wrap_mode=Pango.WrapMode.WORD_CHAR,
        )
        pad_hint.add_css_class("caption")
        pad_hint.add_css_class("sekai-muted")
        pad_box.append(pad_hint)
        self.remote_pad_revealer.set_child(pad_box)
        remote_group.add(self.remote_pad_revealer)
        page.add(remote_group)

        self._last_continuity_interactive: bool | None = None
        self._render_notifications()
        self._render_handoff_history()
        self._render_transfers()
        self._render_continuity_controls()

    def _build_settings_tab(self) -> None:
        page = Adw.PreferencesPage()
        page.set_title("Ajustes")

        hero, _ = self._make_hero(
            "preferences-system-symbolic",
            "Dispositivos y Ajustes",
            "Emparejamiento Bluetooth LE, Wi-Fi LAN directa, vídeo y FUSE",
        )
        top_g = Adw.PreferencesGroup()
        top_g.add(hero)
        page.add(top_g)

        dev_group = Adw.PreferencesGroup(title="Dispositivo Android y Bluetooth LE")
        scan_btn = Gtk.Button(label="Escanear BLE (8s)")
        scan_btn.add_css_class("sekai-btn")
        scan_btn.connect("clicked", lambda _b: self._scan_ble_devices())
        dev_group.set_header_suffix(scan_btn)

        self.ble_devices_list = Gtk.ListBox()
        self.ble_devices_list.add_css_class("boxed-list")
        self.ble_devices_list.set_selection_mode(Gtk.SelectionMode.NONE)
        dev_group.add(self.ble_devices_list)

        self.entry_mac = Adw.EntryRow(title="Dirección MAC Bluetooth")
        self.entry_uuid = Adw.EntryRow(title="UUID de servicio GATT BLE")
        self.entry_ssid = Adw.EntryRow(title="SSID del Hotspot Wi-Fi Android")
        ssid_pick_btn = Gtk.Button(icon_name="view-list-symbolic", valign=Gtk.Align.CENTER, tooltip_text="Elegir red guardada")
        ssid_pick_btn.add_css_class("flat")
        ssid_pick_btn.connect("clicked", self._on_pick_saved_ssid)
        self.entry_ssid.add_suffix(ssid_pick_btn)

        clear_key_btn = Gtk.Button(label="Restablecer clave")
        clear_key_btn.connect("clicked", lambda _b: self._reset_peer_pubkey())
        self.row_pubkey = self._make_control_row("Clave pública Ed25519 (TOFU)", "Sin clave fijada", [clear_key_btn])

        for w in (self.entry_mac, self.entry_uuid, self.entry_ssid, self.row_pubkey):
            dev_group.add(w)
        page.add(dev_group)

        net_group = Adw.PreferencesGroup(title="Red y Modo de Conexión")
        mode_model = Gtk.StringList.new(["Automático (Wi-Fi LAN prioritario)", "Solo Wi-Fi LAN directa", "Solo BLE + Hotspot Android"])
        self.combo_mode = Adw.ComboRow(title="Modo de conexión", model=mode_model)

        self.switch_auto_connect_lan = Adw.SwitchRow(
            title="Conectar automáticamente en Wi-Fi LAN",
            subtitle="Detecta tu móvil en el mismo router sin pulsar nada",
        )
        self.switch_auto_connect_lan.set_active(True)
        self.switch_auto_hotspot = Adw.SwitchRow(
            title="Permitir Hotspot automático como respaldo",
            subtitle="Desactivado por defecto: nunca enciende el hotspot salvo que lo pidas",
        )
        self.switch_auto_hotspot.set_active(False)
        self.switch_require_encryption = Adw.SwitchRow(
            title="Exigir cifrado E2E (AES-256-GCM)",
            subtitle="Protege el enlace TCP tras el handshake; rechaza sesiones sin cifrado",
        )
        self.switch_require_encryption.set_active(True)

        self.entry_direct_host = Adw.EntryRow(title="IP Wi-Fi LAN directa (direct_host)")
        lan_scan_btn = Gtk.Button(icon_name="system-search-symbolic", valign=Gtk.Align.CENTER, tooltip_text="Buscar móvil en Wi-Fi LAN")
        lan_scan_btn.add_css_class("flat")
        lan_scan_btn.connect("clicked", lambda _b, btn=lan_scan_btn: self._discover_lan_devices(btn))
        self.entry_direct_host.add_suffix(lan_scan_btn)
        adb_ip_btn = Gtk.Button(icon_name="network-wired-symbolic", valign=Gtk.Align.CENTER, tooltip_text="Detectar IP por ADB")
        adb_ip_btn.add_css_class("flat")
        adb_ip_btn.connect("clicked", lambda _b: self._detect_lan_ip_via_adb())
        self.entry_direct_host.add_suffix(adb_ip_btn)

        self.entry_gateway_ip = Adw.EntryRow(title="IP Gateway Hotspot")
        self.spin_tcp_port = Adw.SpinRow.new_with_range(1, 65535, 1)
        self.spin_tcp_port.set_title("Puerto TCP de datos")
        self.spin_discovery_port = Adw.SpinRow.new_with_range(1024, 65535, 1)
        self.spin_discovery_port.set_title("Puerto descubrimiento LAN (UDP)")
        self.spin_discovery_port.set_value(55778)
        self.spin_cooldown = Adw.SpinRow.new_with_range(1, 600, 5)
        self.spin_cooldown.set_title("Cooldown reconexión Bluetooth (s)")
        self.spin_retries = Adw.SpinRow.new_with_range(0, 50, 1)
        self.spin_retries.set_title("Máximo reintentos")

        for w in (
            self.combo_mode,
            self.switch_auto_connect_lan,
            self.switch_auto_hotspot,
            self.switch_require_encryption,
            self.entry_direct_host,
            self.entry_gateway_ip,
            self.spin_tcp_port,
            self.spin_discovery_port,
            self.spin_cooldown,
            self.spin_retries,
        ):
            net_group.add(w)
        page.add(net_group)

        stream_group = Adw.PreferencesGroup(title="Transmisión de pantalla")
        self.spin_fps = Adw.SpinRow.new_with_range(15, 120, 5)
        self.spin_fps.set_title("FPS máximos")
        self.spin_bitrate = Adw.SpinRow.new_with_range(1, 50, 1)
        self.spin_bitrate.set_title("Bitrate (Mbps)")
        self.combo_codec = Adw.ComboRow(title="Códec de vídeo", model=Gtk.StringList.new(["H.264 (video/avc)", "H.265 / HEVC (video/hevc)"]))
        for w in (self.spin_fps, self.spin_bitrate, self.combo_codec):
            stream_group.add(w)
        page.add(stream_group)

        files_cfg_group = Adw.PreferencesGroup(title="Archivos FUSE")
        self.entry_mount_point = Adw.EntryRow(title="Carpeta de montaje local")
        self.switch_auto_mount = Adw.SwitchRow(title="Montar automáticamente al conectar", subtitle="Desmonta al suspender o cerrar")
        files_cfg_group.add(self.entry_mount_point)
        files_cfg_group.add(self.switch_auto_mount)
        page.add(files_cfg_group)

        continuity_cfg_group = Adw.PreferencesGroup(title="Continuidad")
        self.switch_notifications_enabled = Adw.SwitchRow(
            title="Sincronizar notificaciones del móvil",
            subtitle="Muestra avisos de Android y permite responder o descartar desde Linux",
        )
        self.switch_notifications_enabled.set_active(True)
        self.switch_auto_open_handoff = Adw.SwitchRow(
            title="Abrir automáticamente enlaces Handoff",
            subtitle="Abre en el navegador los enlaces enviados desde Android",
        )
        self.switch_auto_open_handoff.set_active(True)
        self.switch_sync_phone_media = Adw.SwitchRow(
            title="Sincronizar multimedia del móvil",
            subtitle="Muestra reproducción actual y controles remotos en Continuidad",
        )
        self.switch_sync_phone_media.set_active(True)
        self.entry_downloads_dir = Adw.EntryRow(title="Carpeta de descargas rápidas")
        self.entry_downloads_dir.set_text("~/Downloads/Controid")
        self.switch_auto_copy_otp = Adw.SwitchRow(
            title="Auto-copiar códigos 2FA (OTP)",
            subtitle="Copia automáticamente al portapapeles de Linux los códigos detectados en notificaciones",
        )
        self.switch_auto_copy_otp.set_active(True)
        self.switch_auto_pause_pc_media = Adw.SwitchRow(
            title="Pausar música del PC al reproducir en móvil",
            subtitle="Pausa reproductores MPRIS del PC cuando Android inicia reproducción",
        )
        self.switch_auto_pause_pc_media.set_active(True)
        self.switch_battery_alerts = Adw.SwitchRow(
            title="Alertas de batería del móvil (≤15% y 100%)",
            subtitle="Muestra avisos en el escritorio con batería baja o carga completa",
        )
        self.switch_battery_alerts.set_active(True)
        btn_copy_hypr = Gtk.Button(label="Copiar atajo")
        btn_copy_hypr.connect("clicked", lambda _b: self._copy_hyprland_shortcut())
        row_hypr = self._make_control_row(
            "Atajo rápido de Control Universal (Hyprland)",
            HYPRLAND_CONTROL_SNIPPET,
            [btn_copy_hypr],
        )
        for w in (
            self.switch_notifications_enabled,
            self.switch_auto_open_handoff,
            self.switch_sync_phone_media,
            self.switch_auto_copy_otp,
            self.switch_auto_pause_pc_media,
            self.switch_battery_alerts,
            self.entry_downloads_dir,
            row_hypr,
        ):
            continuity_cfg_group.add(w)
        page.add(continuity_cfg_group)

        save_group = Adw.PreferencesGroup()
        reload_btn = Gtk.Button(label="Recargar")
        reload_btn.connect("clicked", lambda _b: self._load_config_async())
        save_btn = Gtk.Button(label="Guardar y aplicar")
        save_btn.add_css_class("suggested-action")
        save_btn.connect("clicked", lambda _b: self._save_config_async())
        save_group.add(self._make_control_row("Aplicar configuración", f"Archivo: {config_path()}", [reload_btn, save_btn]))
        page.add(save_group)

        sp = self.view_stack.add_titled(page, "settings", "Ajustes")
        sp.set_icon_name("preferences-system-symbolic")

    def _build_diagnostics_tab(self) -> None:
        page = Adw.PreferencesPage()
        page.set_title("Logs")

        hero, _ = self._make_hero(
            "utilities-terminal-symbolic",
            "Diagnóstico y Registro",
            "Dependencias del sistema, ADB y registro en vivo del demonio",
        )
        top_g = Adw.PreferencesGroup()
        top_g.add(hero)
        page.add(top_g)

        health_group = Adw.PreferencesGroup(title="Salud del sistema y dependencias")
        btn_open_apk = Gtk.Button(label="Abrir app en móvil (ADB)")
        btn_open_apk.connect("clicked", lambda _b: self._launch_android_app_adb())
        btn_recheck = Gtk.Button(label="Volver a comprobar")
        btn_recheck.connect("clicked", lambda _b: self._refresh_diagnostics())
        health_group.add(self._make_control_row("Acciones de diagnóstico", "Verifica herramientas o abre Controid en Android", [btn_open_apk, btn_recheck]))

        self.diag_list = Gtk.ListBox()
        self.diag_list.add_css_class("boxed-list")
        self.diag_list.set_selection_mode(Gtk.SelectionMode.NONE)
        health_group.add(self.diag_list)
        page.add(health_group)

        logs_group = Adw.PreferencesGroup(title="Registro de eventos y servicio")
        btn_refresh_logs = Gtk.Button(label="Actualizar logs")
        btn_refresh_logs.add_css_class("sekai-btn")
        btn_refresh_logs.connect("clicked", lambda _b: self._refresh_journal())
        logs_group.set_header_suffix(btn_refresh_logs)

        log_frame = Gtk.Frame()
        log_frame.add_css_class("sekai-frame")
        log_scroll = Gtk.ScrolledWindow(min_content_height=240, max_content_height=340)
        self.logs_view = Gtk.TextView(editable=False, monospace=True, wrap_mode=Gtk.WrapMode.WORD_CHAR)
        self.logs_view.set_top_margin(8)
        self.logs_view.set_bottom_margin(8)
        self.logs_view.set_left_margin(10)
        self.logs_view.set_right_margin(10)
        log_scroll.set_child(self.logs_view)
        log_frame.set_child(log_scroll)
        logs_group.add(log_frame)
        page.add(logs_group)

        sp = self.view_stack.add_titled(page, "diagnostics", "Logs")
        sp.set_icon_name("utilities-terminal-symbolic")

    # ------------------------------------------------------------------ Helpers

    def _toast(self, message: str) -> None:
        GLib.idle_add(lambda m=message: self.toast_overlay.add_toast(Adw.Toast.new(m)) or False)

    def _clear_error_banner(self) -> None:
        self.last_error = None
        self.error_banner.set_revealed(False)

    def _show_error(self, message: str) -> None:
        self.last_error = message
        self.error_banner.set_title(message)
        self.error_banner.set_revealed(True)

    def _on_close_request(self, _win: Gtk.Window) -> bool:
        self._stop_flag.set()
        if hasattr(self, "remote_pad_controller"):
            self.remote_pad_controller.shutdown()
        return False

    def _periodic_poll(self) -> bool:
        if self._stop_flag.is_set():
            return False
        self._refresh_status_once()
        self._refresh_systemd_status()
        return True

    def _render_status(self) -> None:
        state_key = "offline" if not self.daemon_online else str(self.telemetry.get("state", "idle"))
        label = STATE_LABELS.get(state_key, state_key)
        is_connected = state_key == "connected"
        encrypted = bool(self.telemetry.get("encrypted", False))
        self.header_badge.set_text(f"◆ {'Conectado' if is_connected else label.split('(')[0].strip()}")
        self.row_link_state.set_subtitle(f"{label} • E2E AES-256-GCM" if (is_connected and encrypted) else label)

        bat = self.telemetry.get("battery")
        chg = bool(self.telemetry.get("charging", False))
        bat_txt = f"{bat}% {'⚡' if chg else ''}".strip() if isinstance(bat, int) else "—"
        self.row_battery.set_subtitle(f"{bat}% {'(Cargando)' if chg else '(En batería)'}" if isinstance(bat, int) else "No disponible")

        hid = bool(self.telemetry.get("hid_connected", False))
        teth = bool(self.telemetry.get("tethering", False))
        hid_txt = "BT HID" if hid else ("TCP Live" if state_key == "connected" else "En espera")
        self.row_hid.set_subtitle("Conectado vía Bluetooth HID nativo" if hid else ("Fallback TCP activo" if state_key == "connected" else "En espera"))

        stream_txt = f"Activa {self.stream_resolution or ''}".strip() if self.stream_active else ("Lista" if state_key == "connected" else "Inactiva")
        self.row_stream.set_subtitle(
            f"Activa ({self.stream_resolution})" if self.stream_active and self.stream_resolution else (
                "Activa" if self.stream_active else ("Inactiva — Listo para transmitir" if state_key == "connected" else "Inactiva")
            )
        )

        dev = self.config_data.get("device", {})
        net = self.config_data.get("network", {})
        mode = str(net.get("connection_mode", "auto"))
        direct = str(net.get("direct_host", "")).strip() or "sin IP directa"
        gateway_ip = str(net.get("gateway_ip", "192.168.43.1")).strip() or "192.168.43.1"
        mac = str(dev.get("mac_address", "")).strip() or "sin MAC"
        ssid = str(dev.get("hotspot_ssid", "")).strip() or "sin SSID"
        port = net.get("tcp_port", 55777)
        transport = str(self.telemetry.get("transport") or "none").lower()
        peer_ip = self.telemetry.get("peer_ip")
        peer_ip_str = str(peer_ip).strip() if peer_ip else ""

        can_cmd = self.daemon_online
        is_connected = state_key == "connected"
        hotspot_connected = is_connected and teth

        cfg_summary = f"Modo: {mode} | LAN: {direct}:{port} | MAC BT: {mac} | SSID: {ssid} | Hotspot: {'activo' if teth else 'inactivo'}"
        if is_connected:
            if transport == "hotspot" or (transport == "none" and teth):
                active_link = f"Enlace activo: Hotspot Android ({peer_ip_str or gateway_ip})"
            else:
                active_link = f"Enlace activo: Wi-Fi LAN ({peer_ip_str or direct})"
            self.row_endpoint.set_subtitle(f"{active_link} | {cfg_summary}")
        else:
            self.row_endpoint.set_subtitle(cfg_summary)

        if hasattr(self, "panel_hero_sub"):
            if is_connected:
                hero_transport = "Hotspot" if (transport == "hotspot" or (transport == "none" and teth)) else "Wi-Fi LAN"
                enc_suffix = " • E2E AES-256-GCM" if encrypted else ""
                self.panel_hero_sub.set_text(f"Conectado por {hero_transport} • {peer_ip_str or direct}:{port}{enc_suffix}")
            else:
                self.panel_hero_sub.set_text(f"{label} • LAN {direct}:{port}")
        if hasattr(self, "panel_hero_chip"):
            if not self.daemon_online:
                self.panel_hero_chip.set_text("Demonio offline")
            elif is_connected and encrypted:
                self.panel_hero_chip.set_text(f"E2E AES-256-GCM • {port}")
            else:
                self.panel_hero_chip.set_text(f"{mode.upper()} • {port}")

        self.btn_connect.set_sensitive(can_cmd and not is_connected)
        self.btn_disconnect.set_sensitive(can_cmd and state_key != "idle")
        if is_connected and not teth:
            hs_label = "Cambiar a Hotspot"
        elif state_key == "idle":
            hs_label = "Activar Hotspot manualmente"
        else:
            hs_label = "Activar Hotspot"
        self.btn_hs_on.set_label(hs_label)
        self.btn_hs_on.set_sensitive(can_cmd and not hotspot_connected)
        self.btn_hs_off.set_sensitive(can_cmd)
        self.btn_stream_start.set_sensitive(can_cmd and is_connected and not self.stream_active)
        self.btn_stream_stop.set_sensitive(can_cmd and self.stream_active)
        for btn in self.nav_buttons:
            btn.set_sensitive(can_cmd and is_connected)

        files_mounted = bool(self.files_status.get("mounted", False))
        raw_mp = str(self.files_status.get("mount_point") or self.config_data.get("files", {}).get("mount_point") or "~/Controid")
        mount_point = os.path.expanduser(raw_mp)
        files_err = self.files_status.get("error")
        if files_mounted:
            self.row_files.set_subtitle(f"Montado en {mount_point}")
        elif isinstance(files_err, str) and files_err:
            self.row_files.set_subtitle(f"Desmontado ({mount_point}) — Error: {files_err}")
        else:
            self.row_files.set_subtitle(f"Desmontado ({mount_point})")
        self.btn_files_mount.set_sensitive(can_cmd and is_connected and not files_mounted)
        self.btn_files_unmount.set_sensitive(can_cmd and files_mounted)
        self.btn_files_open.set_sensitive(files_mounted)

        if hasattr(self, "stat_vals"):
            self.stat_vals["link"].set_text("Conectado" if is_connected else label.split("(")[0].strip())
            self.stat_vals["battery"].set_text(bat_txt)
            self.stat_vals["hid"].set_text(hid_txt)
            self.stat_vals["stream"].set_text(stream_txt)
            self.stat_vals["files"].set_text("Montado" if files_mounted else "Desmontado")

        if hasattr(self, "notif_list"):
            self._render_continuity_controls()

    def _open_mount_folder(self) -> None:
        raw_mp = str(self.files_status.get("mount_point") or self.config_data.get("files", {}).get("mount_point") or "~/Controid")
        mount_point = Path(os.path.expanduser(raw_mp))
        if not mount_point.exists():
            self._toast(f"La carpeta no existe: {mount_point}")
            return
        try:
            subprocess.Popen(["xdg-open", str(mount_point)], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        except Exception as exc:
            self._toast(f"No se pudo abrir el gestor: {exc}")

    # ------------------------------------------------------------------ IPC & Async Tasks

    def _refresh_status_once(self) -> None:
        def worker() -> None:
            try:
                res = ipc_call("device.status", timeout=2.5)
                files_res: dict[str, Any] | None = None
                try:
                    fr = ipc_call("files.status", timeout=2.5)
                    if isinstance(fr, dict):
                        files_res = fr
                except Exception:
                    files_res = None
                if isinstance(res, dict):
                    GLib.idle_add(lambda r=res, f=files_res: self._on_status_loaded(r, f) or False)
            except Exception:
                GLib.idle_add(lambda: self._on_daemon_offline() or False)

        threading.Thread(target=worker, daemon=True).start()

    def _on_status_loaded(self, res: dict[str, Any], files_res: dict[str, Any] | None = None) -> None:
        was_online = self.daemon_online
        prev_state = self.telemetry.get("state")
        self.daemon_online = True
        self.telemetry.update(res)
        self.telemetry["encrypted"] = bool(res.get("encrypted", False))
        if isinstance(files_res, dict):
            self.files_status.update(files_res)
        if res.get("state") == "connected":
            self._clear_error_banner()
        if not was_online or (prev_state != "connected" and res.get("state") == "connected"):
            self._refresh_continuity_once()
        elif res.get("state") == "idle" and prev_state != "idle":
            self._reset_continuity_live_state()
        self._render_status()

    def _on_daemon_offline(self) -> None:
        self.daemon_online = False
        self.stream_active = False
        self.telemetry["transport"] = "none"
        self.telemetry["peer_ip"] = None
        self.telemetry["encrypted"] = False
        self.files_status["mounted"] = False
        self.files_status["connected"] = False
        self._reset_continuity_live_state()
        self._render_status()

    @staticmethod
    def _format_action_toast(method: str, res: Any) -> str:
        status = res.get("status") if isinstance(res, dict) else None
        if method == "hotspot.enable":
            if status == "starting":
                return "Activando Hotspot por BLE…"
            if status == "connected":
                return "Hotspot ya activo y conectado"
            if status:
                return f"Hotspot: {status}"
        elif method == "hotspot.disable":
            return "Apagando Hotspot…"
        elif method == "connection.resume":
            if status == "connected":
                return "Ya conectado"
            if status in ("starting", "resuming"):
                return "Iniciando conexión…"
        elif method == "connection.disconnect":
            return "Desconectando…"
        return f"Comando '{method}' enviado"

    def _send_ipc_action(self, method: str, params: dict[str, Any] | None = None, timeout: float = 15.0) -> None:
        def worker() -> None:
            try:
                res = ipc_call(method, params or {}, timeout=timeout)
                self._toast(self._format_action_toast(method, res))
                GLib.idle_add(lambda r=res: self._after_action(method, r) or False)
            except Exception as exc:
                msg = f"{method}: {exc}"
                GLib.idle_add(lambda m=msg: self._show_error(m) or False)
                self._toast(f"Error: {exc}")

        threading.Thread(target=worker, daemon=True).start()

    def _after_action(self, method: str, res: Any) -> None:
        self._append_event_log(f"CMD {method} -> {json.dumps(res) if res is not None else 'ok'}")
        if method in ("connection.disconnect", "hotspot.disable"):
            self._clear_error_banner()
        if method in ("files.mount", "files.unmount") and isinstance(res, dict):
            self.files_status.update(res)
            self._render_status()
        self._refresh_status_once()

    def _start_stream(self) -> None:
        fps = int(self.spin_fps.get_value())
        bitrate = int(self.spin_bitrate.get_value())
        codec = "h265" if self.combo_codec.get_selected() == 1 else "h264"
        self._send_ipc_action("stream.start", {"max_fps": fps, "bitrate_mbps": bitrate, "codec": codec}, timeout=15.0)

    def _ipc_event_loop(self) -> None:
        while not self._stop_flag.is_set():
            sock_file = socket_path()
            if not sock_file.exists():
                time.sleep(2.0)
                continue
            try:
                with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
                    sock.settimeout(5.0)
                    sock.connect(str(sock_file))
                    sub = json.dumps({"id": 1, "method": "events.subscribe", "params": {}}) + "\n"
                    sock.sendall(sub.encode("utf-8"))
                    sock.settimeout(None)
                    buf = b""
                    ack_seen = False
                    while not self._stop_flag.is_set():
                        chunk = sock.recv(4096)
                        if not chunk:
                            break
                        buf += chunk
                        while b"\n" in buf:
                            raw_line, buf = buf.split(b"\n", 1)
                            text = raw_line.decode("utf-8", errors="replace").strip()
                            if not text:
                                continue
                            obj = json.loads(text)
                            if not ack_seen:
                                ack_seen = True
                                GLib.idle_add(lambda: (self._refresh_status_once(), self._refresh_continuity_once())[1] or False)
                                continue
                            if "event" in obj:
                                GLib.idle_add(lambda ev=obj: self._handle_ipc_event(ev) or False)
            except Exception:
                time.sleep(2.0)

    def _handle_ipc_event(self, ev: dict[str, Any]) -> None:
        name = str(ev.get("event", ""))
        data = ev.get("data") if isinstance(ev.get("data"), dict) else {}
        self.daemon_online = True
        if name != "device.status":
            self._append_event_log(f"EVT {name}: {json.dumps(data, ensure_ascii=False)}")

        if name == "link.state_changed":
            prev_state = self.telemetry.get("state")
            st = str(data.get("state", "idle"))
            self.telemetry["state"] = st
            if "transport" in data:
                self.telemetry["transport"] = data["transport"]
            elif st == "idle":
                self.telemetry["transport"] = "none"
            if "peer_ip" in data:
                self.telemetry["peer_ip"] = data["peer_ip"]
            elif st == "idle":
                self.telemetry["peer_ip"] = None
            if data.get("encrypted") is not None:
                self.telemetry["encrypted"] = bool(data.get("encrypted"))
            elif st == "idle":
                self.telemetry["encrypted"] = False
            if st == "connected":
                self._clear_error_banner()
                if prev_state != "connected":
                    self._refresh_continuity_once()
            elif st == "idle":
                self._reset_continuity_live_state()
        elif name == "device.status":
            self.telemetry.update(data)
            self.telemetry["encrypted"] = bool(data.get("encrypted", False))
        elif name in ("error.tethering", "link.error"):
            msg = str(data.get("message") or "Error de conexión")
            code = data.get("code")
            self._show_error(f"[{code}] {msg}" if code else msg)
        elif name == "stream.state":
            self.stream_active = bool(data.get("active", False))
            w = int(data.get("width", 0) or 0)
            h = int(data.get("height", 0) or 0)
            self.stream_resolution = f"{w}x{h}" if w > 0 and h > 0 else None
        elif name == "files.state":
            self.files_status.update(data)
        elif name == "clipboard.received":
            mime = str(data.get("mime", "text/plain"))
            size_bytes = int(data.get("size_bytes") or data.get("bytes") or 0)
            text = data.get("text")
            file_path = data.get("file_path") if isinstance(data.get("file_path"), str) else None
            self._add_clipboard_history("Recibido de Android", mime, text if isinstance(text, str) else None, size_bytes=size_bytes, file_path=file_path)
        elif name == "notification.posted":
            self._upsert_notification(data)
            self._render_notifications()
        elif name == "notification.removed":
            key = str(data.get("key") or "")
            if key:
                self.continuity_notifications = [n for n in self.continuity_notifications if str(n.get("key") or "") != key]
                self._reply_drafts.pop(key, None)
                self._render_notifications()
        elif name == "notification.snapshot":
            raw_list = data.get("notifications")
            if isinstance(raw_list, list):
                self._set_notifications_snapshot(raw_list)
                self._render_notifications()
        elif name == "handoff.received":
            url = str(data.get("url") or "").strip()
            if url:
                title = data.get("title") if isinstance(data.get("title"), str) else None
                opened = bool(data.get("opened", False))
                self._add_handoff_history(url, title, opened)
                if not opened:
                    self._toast(f"Enlace recibido de Android: {title or url}")
        elif name == "phone.media_changed":
            self._update_phone_media(data)
            self._render_continuity_controls()
        elif name == "device.find_phone_state":
            self.find_phone_active = bool(data.get("active", False))
            self._render_continuity_controls()
        elif name == "file.transfer_progress":
            self._upsert_transfer(data)
            self._render_transfers()
        elif name == "file.received":
            tx_id = str(data.get("id") or "")
            tx_name = str(data.get("name") or "archivo")
            tx_size = int(data.get("size") or 0)
            self._upsert_transfer(
                {
                    "id": tx_id,
                    "direction": "inbound",
                    "name": tx_name,
                    "mime": str(data.get("mime") or ""),
                    "size": tx_size,
                    "transferred": tx_size,
                    "state": "completed",
                    "path": data.get("path"),
                    "error": None,
                }
            )
            self._render_transfers()
            self._toast(f"Archivo recibido de Android: {tx_name}")
        elif name == "otp.detected":
            app = str(data.get("app_name") or data.get("app") or data.get("package") or "Android").strip() or "Android"
            code = str(data.get("code") or data.get("otp") or "").strip()
            self._toast(f"Código 2FA detectado ({app}): {code}" if code else f"Código 2FA detectado ({app})")
        elif name == "media.pc_auto_paused":
            self._toast("Música del PC pausada automáticamente al reproducir en Android")
        elif name == "config.changed":
            self._apply_loaded_config(data)

        self._render_status()

    # ------------------------------------------------------------------ Clipboard

    def _paste_local_clipboard(self) -> None:
        text_mimes = ("text/plain;charset=utf-8", "text/plain", "UTF8_STRING", "STRING", "TEXT")

        def read_via_gdk_fallback() -> None:
            disp = Gdk.Display.get_default()
            if not disp:
                self._toast("No hay texto en el portapapeles")
                return
            clip = disp.get_clipboard()
            formats = clip.get_formats()
            mime_types = formats.get_mime_types() if formats else []
            if any(m.startswith("image/") for m in mime_types) and not any(m in text_mimes or m.startswith("text/") for m in mime_types):
                self._toast("El portapapeles contiene una imagen (se sincroniza automáticamente al copiar)")
                return

            def on_read(src: Gdk.Clipboard, res: Gio.AsyncResult) -> None:
                try:
                    text = src.read_text_finish(res)
                except Exception:
                    text = None
                if text:
                    self.clip_text_view.get_buffer().set_text(text)
                else:
                    self._toast("No hay texto disponible en el portapapeles")

            clip.read_text_async(None, on_read)

        def worker() -> None:
            session = detect_session_kind()
            if session == "wayland" and shutil.which("wl-paste"):
                rc_types, types_out, _ = run_cmd(["wl-paste", "--list-types"], timeout=2.0)
                offered = [l.strip() for l in types_out.splitlines() if l.strip()] if rc_types == 0 else []
                chosen_text_mime = next((m for m in text_mimes if m in offered), None)
                if chosen_text_mime:
                    rc, out, _ = run_cmd(["wl-paste", "--type", chosen_text_mime, "--no-newline"], timeout=2.0)
                    if rc == 0 and out:
                        GLib.idle_add(lambda o=out: self.clip_text_view.get_buffer().set_text(o) or False)
                        return
                if any(m.startswith("image/") for m in offered):
                    GLib.idle_add(lambda: self._toast("El portapapeles contiene una imagen") or False)
                    return
                if not offered:
                    rc, out, _ = run_cmd(["wl-paste", "--no-newline"], timeout=2.0)
                    if rc == 0 and out:
                        GLib.idle_add(lambda o=out: self.clip_text_view.get_buffer().set_text(o) or False)
                        return

            if os.environ.get("DISPLAY"):
                if shutil.which("xclip"):
                    rc_t, t_out, _ = run_cmd(["xclip", "-o", "-selection", "clipboard", "-t", "TARGETS"], timeout=2.0)
                    offered_x = [l.strip() for l in t_out.splitlines() if l.strip()] if rc_t == 0 else []
                    chosen_x = next((m for m in text_mimes if m in offered_x), None)
                    if chosen_x:
                        rc_x, x_out, _ = run_cmd(["xclip", "-o", "-selection", "clipboard", "-t", chosen_x], timeout=2.0)
                        if rc_x == 0 and x_out:
                            GLib.idle_add(lambda o=x_out: self.clip_text_view.get_buffer().set_text(o) or False)
                            return
                    rc_x, x_out, _ = run_cmd(["xclip", "-o", "-selection", "clipboard"], timeout=2.0)
                    if rc_x == 0 and x_out:
                        GLib.idle_add(lambda o=x_out: self.clip_text_view.get_buffer().set_text(o) or False)
                        return
                elif shutil.which("xsel"):
                    rc_s, s_out, _ = run_cmd(["xsel", "-ob"], timeout=2.0)
                    if rc_s == 0 and s_out:
                        GLib.idle_add(lambda o=s_out: self.clip_text_view.get_buffer().set_text(o) or False)
                        return

            GLib.idle_add(lambda: read_via_gdk_fallback() or False)

        threading.Thread(target=worker, daemon=True).start()

    def _send_clipboard_text(self) -> None:
        buf = self.clip_text_view.get_buffer()
        start, end = buf.get_bounds()
        text = buf.get_text(start, end, False)
        if not text:
            self._toast("Escribe o pega algún texto primero")
            return
        mime_item = self.clip_mime_dropdown.get_selected_item()
        mime = mime_item.get_string() if mime_item else "text/plain"

        def worker() -> None:
            try:
                ipc_call("clipboard.send", {"mime": mime, "data": text}, timeout=10.0)
                GLib.idle_add(lambda: (self._add_clipboard_history("Enviado a Android", mime, text), self._toast("Portapapeles enviado al teléfono"))[1] or False)
            except Exception as exc:
                self._toast(f"No se pudo enviar: {exc}")

        threading.Thread(target=worker, daemon=True).start()

    @staticmethod
    def _format_bytes(size: int) -> str:
        if size < 1024:
            return f"{size} B"
        if size < 1024 * 1024:
            return f"{size / 1024:.1f} KiB"
        return f"{size / (1024 * 1024):.2f} MiB"

    def _add_clipboard_history(self, direction: str, mime: str, text: str | None = None, *, size_bytes: int = 0, file_path: str | None = None) -> None:
        if self.clip_empty_row.get_parent() is self.clip_history_list:
            self.clip_history_list.remove(self.clip_empty_row)
        stamp = datetime.now().strftime("%H:%M:%S")

        if isinstance(text, str):
            snippet = text.replace("\n", " ")[:140]
            row = Adw.ActionRow(title=html.escape(f"[{stamp}] {direction} ({mime})"), subtitle=html.escape(snippet or "(vacío)"))
            copy_btn = Gtk.Button(label="Copiar", valign=Gtk.Align.CENTER)
            copy_btn.add_css_class("sekai-btn")
            copy_btn.connect("clicked", lambda _b, t=text: self._copy_to_pc_clipboard(t))
            row.add_suffix(copy_btn)
            self.clip_history_list.prepend(row)
            return

        image_tex: Gdk.Texture | None = None
        if file_path and Path(file_path).is_file():
            try:
                image_tex = Gdk.Texture.new_from_filename(file_path)
            except Exception:
                image_tex = None
        size_label = self._format_bytes(size_bytes) if size_bytes > 0 else "tamaño desconocido"
        subtitle = (
            f"Imagen {image_tex.get_width()}×{image_tex.get_height()} • {size_label}"
            if image_tex is not None
            else (f"Imagen ({mime}) • {size_label}" if mime.startswith("image/") else f"Binario ({mime}) • {size_label}")
        )
        row = Adw.ActionRow(title=html.escape(f"[{stamp}] {direction} ({mime})"), subtitle=html.escape(subtitle))
        if image_tex is not None:
            thumb = Gtk.Image.new_from_paintable(image_tex)
            thumb.set_pixel_size(36)
            row.add_prefix(thumb)
        if file_path and Path(file_path).is_file():
            copy_btn = Gtk.Button(label="Copiar imagen" if mime.startswith("image/") else "Copiar", valign=Gtk.Align.CENTER)
            copy_btn.add_css_class("sekai-btn")
            copy_btn.connect("clicked", lambda _b, p=file_path, m=mime: self._copy_file_to_pc_clipboard(p, m))
            row.add_suffix(copy_btn)
        self.clip_history_list.prepend(row)

    def _copy_to_pc_clipboard(self, text: str) -> None:
        disp = Gdk.Display.get_default()
        if disp:
            disp.get_clipboard().set(text)
            self._toast("Copiado al portapapeles de Linux")

    def _copy_file_to_pc_clipboard(self, file_path: str, mime: str) -> None:
        path = Path(file_path)
        if not path.is_file():
            self._toast("La imagen ya no está disponible")
            return
        if detect_session_kind() == "wayland" and shutil.which("wl-copy"):
            def worker() -> None:
                try:
                    with path.open("rb") as fh:
                        proc = subprocess.run(["wl-copy", "--type", mime], stdin=fh, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=3.0, check=False)
                    if proc.returncode != 0:
                        raise RuntimeError(f"wl-copy código {proc.returncode}")
                    GLib.idle_add(lambda: self._toast("Imagen copiada al portapapeles") or False)
                except Exception as exc:
                    GLib.idle_add(lambda e=str(exc): self._toast(f"No se pudo copiar imagen: {e}") or False)

            threading.Thread(target=worker, daemon=True).start()
            return
        disp = Gdk.Display.get_default()
        if disp:
            try:
                disp.get_clipboard().set(Gdk.Texture.new_from_filename(file_path))
                self._toast("Imagen copiada al portapapeles")
            except Exception as exc:
                self._toast(f"No se pudo copiar imagen: {exc}")

    def _clear_clipboard_history(self) -> None:
        child = self.clip_history_list.get_first_child()
        while child is not None:
            nxt = child.get_next_sibling()
            self.clip_history_list.remove(child)
            child = nxt
        self.clip_history_list.append(self.clip_empty_row)

    # ------------------------------------------------------------------ Continuity

    @staticmethod
    def _format_timestamp_ms(ts_ms: Any) -> str:
        try:
            ms = int(ts_ms or 0)
            if ms <= 0:
                return ""
            return datetime.fromtimestamp(ms / 1000.0).strftime("%H:%M")
        except Exception:
            return ""

    @staticmethod
    def _clear_listbox(listbox: Gtk.ListBox) -> None:
        child = listbox.get_first_child()
        while child is not None:
            nxt = child.get_next_sibling()
            listbox.remove(child)
            child = nxt

    def _reset_continuity_live_state(self) -> None:
        self.continuity_notifications = []
        self._reply_drafts.clear()
        self.phone_media = {
            "playing": False,
            "title": "",
            "artist": "",
            "album": "",
            "app": "",
            "volume_pct": 0,
            "muted": False,
        }
        self.find_phone_active = False
        self.file_transfers = []
        self._remote_buttons_mask = 0
        if hasattr(self, "notif_list"):
            self._render_notifications()
            self._render_transfers()
            self._render_continuity_controls()

    def _set_notifications_snapshot(self, raw_list: list[Any]) -> None:
        items = [n for n in raw_list if isinstance(n, dict)]
        items.sort(key=lambda n: int(n.get("timestamp_ms") or 0), reverse=True)
        self.continuity_notifications = items
        valid_keys = {str(n.get("key") or "") for n in items}
        for k in list(self._reply_drafts):
            if k not in valid_keys:
                self._reply_drafts.pop(k, None)

    def _upsert_notification(self, notif: dict[str, Any]) -> None:
        if not isinstance(notif, dict):
            return
        key = str(notif.get("key") or "")
        filtered = [n for n in self.continuity_notifications if not (key and str(n.get("key") or "") == key)]
        filtered.insert(0, notif)
        filtered.sort(key=lambda n: int(n.get("timestamp_ms") or 0), reverse=True)
        self.continuity_notifications = filtered

    def _update_phone_media(self, data: dict[str, Any]) -> None:
        if not isinstance(data, dict):
            return
        self.phone_media = {
            "playing": bool(data.get("playing", False)),
            "title": str(data.get("title") or ""),
            "artist": str(data.get("artist") or ""),
            "album": str(data.get("album") or ""),
            "app": str(data.get("app") or ""),
            "volume_pct": int(data.get("volume_pct") or 0),
            "muted": bool(data.get("muted", False)),
        }

    def _refresh_continuity_once(self) -> None:
        def worker() -> None:
            notifs: list[dict[str, Any]] | None = None
            media: dict[str, Any] | None = None
            transfers: list[dict[str, Any]] | None = None
            try:
                res = ipc_call("notifications.list", {}, timeout=3.0)
                if isinstance(res, dict) and isinstance(res.get("notifications"), list):
                    notifs = [n for n in res["notifications"] if isinstance(n, dict)]
            except Exception:
                notifs = None
            try:
                m_res = ipc_call("phone.media_status", {}, timeout=3.0)
                if isinstance(m_res, dict):
                    media = m_res
            except Exception:
                media = None
            try:
                t_res = ipc_call("file.transfers", {}, timeout=3.0)
                if isinstance(t_res, dict) and isinstance(t_res.get("transfers"), list):
                    transfers = [t for t in t_res["transfers"] if isinstance(t, dict)]
            except Exception:
                transfers = None

            if notifs is not None or media is not None or transfers is not None:
                GLib.idle_add(lambda n=notifs, m=media, t=transfers: self._on_continuity_loaded(n, m, t) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _on_continuity_loaded(
        self,
        notifs: list[dict[str, Any]] | None,
        media: dict[str, Any] | None,
        transfers: list[dict[str, Any]] | None = None,
    ) -> None:
        if notifs is not None:
            self._set_notifications_snapshot(notifs)
            self._render_notifications()
        if media is not None:
            self._update_phone_media(media)
        if transfers is not None:
            self.file_transfers = transfers
            self._render_transfers()
        self._render_continuity_controls()

    def _render_notifications(self) -> None:
        if not hasattr(self, "notif_list"):
            return
        self._clear_listbox(self.notif_list)
        interactive = self.daemon_online and str(self.telemetry.get("state", "idle")) == "connected"
        self._last_continuity_interactive = interactive

        if not self.continuity_notifications:
            self.notif_list.append(
                Adw.ActionRow(
                    title="Sin notificaciones activas",
                    subtitle="Las notificaciones de Android aparecerán aquí en tiempo real",
                )
            )
            return

        for n in self.continuity_notifications:
            key = str(n.get("key") or "")
            app_name = str(n.get("app_name") or n.get("package") or "Android").strip() or "Android"
            title = str(n.get("title") or "").strip()
            text = str(n.get("text") or "").strip()
            sub_text = str(n.get("sub_text") or "").strip()
            stamp = self._format_timestamp_ms(n.get("timestamp_ms"))
            clearable = bool(n.get("clearable", True))
            can_reply = bool(n.get("can_reply", False))
            reply_label = str(n.get("reply_label") or "Responder").strip() or "Responder"
            actions = n.get("actions") if isinstance(n.get("actions"), list) else []

            row = Adw.PreferencesRow(activatable=False, focusable=False)
            outer = Gtk.Box(
                orientation=Gtk.Orientation.VERTICAL,
                spacing=6,
                margin_top=10,
                margin_bottom=10,
                margin_start=12,
                margin_end=12,
            )

            hdr = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
            meta_parts = [app_name]
            if sub_text:
                meta_parts.append(sub_text)
            if stamp:
                meta_parts.append(stamp)
            meta_lbl = Gtk.Label(label=" • ".join(meta_parts), xalign=0.0, hexpand=True, ellipsize=Pango.EllipsizeMode.END)
            meta_lbl.add_css_class("caption")
            meta_lbl.add_css_class("sekai-muted")
            hdr.append(meta_lbl)

            dismiss_btn = Gtk.Button(label="Descartar", valign=Gtk.Align.CENTER)
            dismiss_btn.add_css_class("sekai-btn")
            dismiss_btn.set_sensitive(interactive and bool(key) and clearable)
            if not clearable:
                dismiss_btn.set_tooltip_text("Notificación persistente de Android")
            dismiss_btn.connect("clicked", lambda _b, k=key: self._dismiss_notification(k))
            hdr.append(dismiss_btn)
            outer.append(hdr)

            if title:
                t_lbl = Gtk.Label(label=title, xalign=0.0, wrap=True, wrap_mode=Pango.WrapMode.WORD_CHAR)
                t_lbl.add_css_class("heading")
                outer.append(t_lbl)
            if text:
                b_lbl = Gtk.Label(label=text, xalign=0.0, wrap=True, wrap_mode=Pango.WrapMode.WORD_CHAR)
                b_lbl.add_css_class("sekai-muted")
                outer.append(b_lbl)

            valid_actions = [a for a in actions if isinstance(a, dict) and str(a.get("id") or "").strip()]
            if valid_actions:
                act_flow = Gtk.FlowBox(
                    selection_mode=Gtk.SelectionMode.NONE,
                    row_spacing=6,
                    column_spacing=8,
                    homogeneous=False,
                    min_children_per_line=1,
                    max_children_per_line=4,
                    hexpand=True,
                )
                for act in valid_actions:
                    act_id = str(act.get("id") or "").strip()
                    act_lbl = str(act.get("label") or act_id).strip() or act_id
                    act_btn = Gtk.Button(label=act_lbl)
                    act_btn.add_css_class("sekai-btn")
                    act_btn.set_sensitive(interactive and bool(key))
                    act_btn.connect("clicked", lambda _b, k=key, aid=act_id: self._trigger_notification_action(k, aid))
                    act_flow.append(Gtk.FlowBoxChild(child=act_btn, focusable=False))
                outer.append(act_flow)

            if can_reply:
                reply_box = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
                reply_entry = Gtk.Entry(placeholder_text=reply_label, hexpand=True)
                if key in self._reply_drafts:
                    reply_entry.set_text(self._reply_drafts[key])
                reply_entry.set_sensitive(interactive and bool(key))
                reply_entry.connect("changed", lambda e, k=key: self._reply_drafts.__setitem__(k, e.get_text()))
                reply_btn = Gtk.Button(label="Enviar")
                reply_btn.add_css_class("suggested-action")
                reply_btn.set_sensitive(interactive and bool(key))
                reply_btn.connect("clicked", lambda _b, k=key, e=reply_entry: self._reply_notification(k, e))
                reply_entry.connect("activate", lambda _e, k=key, e=reply_entry: self._reply_notification(k, e))
                reply_box.append(reply_entry)
                reply_box.append(reply_btn)
                outer.append(reply_box)

            row.set_child(outer)
            self.notif_list.append(row)

    def _add_handoff_history(self, url: str, title: str | None, opened: bool) -> None:
        stamp = datetime.now().strftime("%H:%M:%S")
        self.handoff_history.insert(0, {"url": url, "title": title, "opened": opened, "stamp": stamp})
        self.handoff_history = self.handoff_history[:20]
        self._render_handoff_history()

    def _render_handoff_history(self) -> None:
        if not hasattr(self, "handoff_list"):
            return
        self._clear_listbox(self.handoff_list)
        if not self.handoff_history:
            self.handoff_list.append(
                Adw.ActionRow(
                    title="Sin enlaces recibidos aún",
                    subtitle="Los enlaces enviados desde Android aparecerán aquí para abrirlos al instante",
                )
            )
            return

        for item in self.handoff_history:
            url = item["url"]
            title = item.get("title")
            opened = bool(item.get("opened", False))
            stamp = item.get("stamp", "")
            status_txt = "Abierto automáticamente" if opened else "Recibido"
            row = Adw.ActionRow(
                title=html.escape(title or url),
                subtitle=html.escape(f"[{stamp}] {url} • {status_txt}"),
            )
            open_btn = Gtk.Button(label="Abrir", valign=Gtk.Align.CENTER)
            open_btn.add_css_class("sekai-btn")
            open_btn.connect("clicked", lambda _b, u=url: self._open_handoff_url_locally(u))
            row.add_suffix(open_btn)
            self.handoff_list.append(row)

    def _render_continuity_controls(self) -> None:
        is_connected = self.daemon_online and str(self.telemetry.get("state", "idle")) == "connected"
        if hasattr(self, "continuity_hero_sub"):
            if is_connected:
                count = len(self.continuity_notifications)
                self.continuity_hero_sub.set_text(
                    f"Conectado • {count} notificación(es) activa(s) • Handoff y multimedia listos"
                )
            else:
                self.continuity_hero_sub.set_text(
                    "Conecta Android para sincronizar notificaciones, enlaces Handoff y multimedia"
                )

        if self._last_continuity_interactive != is_connected:
            self._render_notifications()

        if hasattr(self, "btn_handoff_send"):
            self.btn_handoff_send.set_sensitive(is_connected)
        if hasattr(self, "entry_handoff_url"):
            self.entry_handoff_url.set_sensitive(is_connected)

        if hasattr(self, "row_phone_media"):
            playing = bool(self.phone_media.get("playing", False))
            title = str(self.phone_media.get("title") or "").strip()
            artist = str(self.phone_media.get("artist") or "").strip()
            album = str(self.phone_media.get("album") or "").strip()
            app = str(self.phone_media.get("app") or "").strip()
            vol = int(self.phone_media.get("volume_pct") or 0)
            muted = bool(self.phone_media.get("muted", False))

            if title or playing:
                prefix = "▶" if playing else "⏸"
                self.row_phone_media.set_title(html.escape(f"{prefix} {title or 'Reproduciendo en Android'}"))
                details = [p for p in (artist, album, app) if p]
                details.append(f"Volumen: {vol}%{' (Silenciado)' if muted else ''}")
                self.row_phone_media.set_subtitle(html.escape(" • ".join(details)))
            else:
                self.row_phone_media.set_title("Sin reproducción activa")
                if is_connected:
                    self.row_phone_media.set_subtitle(
                        f"Volumen del teléfono: {vol}%{' (Silenciado)' if muted else ''}"
                    )
                else:
                    self.row_phone_media.set_subtitle("Conecta Android para ver reproducción y volumen remoto")

        if getattr(self, "btn_media_play_pause", None) is not None:
            self.btn_media_play_pause.set_label("Pausar" if self.phone_media.get("playing") else "Reproducir")
        if getattr(self, "btn_media_mute", None) is not None:
            self.btn_media_mute.set_label("Quitar silencio" if self.phone_media.get("muted") else "Silenciar")
        for btn in getattr(self, "media_control_buttons", ()):
            btn.set_sensitive(is_connected)

        if hasattr(self, "btn_find_phone") and hasattr(self, "row_find_phone"):
            if self.find_phone_active:
                self.btn_find_phone.set_label("Detener timbre")
                self.btn_find_phone.remove_css_class("suggested-action")
                self.btn_find_phone.add_css_class("sekai-danger")
                self.row_find_phone.set_subtitle("Timbre activo en el teléfono — pulsa para detener")
            else:
                self.btn_find_phone.set_label("Hacer sonar móvil")
                self.btn_find_phone.remove_css_class("sekai-danger")
                self.btn_find_phone.add_css_class("suggested-action")
                self.row_find_phone.set_subtitle("Hace sonar el teléfono al máximo volumen durante 15 s")
            self.btn_find_phone.set_sensitive(is_connected)

        if hasattr(self, "btn_file_send"):
            self.btn_file_send.set_sensitive(is_connected)
        if hasattr(self, "drop_sub_label"):
            dl_dir = str(self.config_data.get("continuity", {}).get("downloads_dir") or "~/Downloads/Controid")
            self.drop_sub_label.set_text(f"Envío directo PC ↔ Android • Recibidos en {dl_dir}")
        if hasattr(self, "entry_remote_text"):
            self.entry_remote_text.set_sensitive(is_connected)
        if hasattr(self, "btn_remote_type"):
            self.btn_remote_type.set_sensitive(is_connected)
        if hasattr(self, "btn_remote_pad_toggle"):
            self.btn_remote_pad_toggle.set_sensitive(is_connected)
            if not is_connected and self.btn_remote_pad_toggle.get_active():
                self.btn_remote_pad_toggle.set_active(False)
        if hasattr(self, "remote_pad_controller"):
            self.remote_pad_controller.disconnected_notice = None if is_connected else "Conecta Android para controlar puntero y teclado"
        if hasattr(self, "remote_pad"):
            self.remote_pad.set_sensitive(is_connected)
            self.remote_pad.queue_draw()

    def _dismiss_notification(self, key: str) -> None:
        if not key:
            return

        def worker() -> None:
            try:
                ipc_call("notifications.dismiss", {"key": key}, timeout=6.0)
                GLib.idle_add(lambda k=key: self._on_notification_dismissed(k) or False)
            except Exception as exc:
                self._toast(f"No se pudo descartar: {exc}")

        threading.Thread(target=worker, daemon=True).start()

    def _on_notification_dismissed(self, key: str) -> None:
        self.continuity_notifications = [n for n in self.continuity_notifications if str(n.get("key") or "") != key]
        self._reply_drafts.pop(key, None)
        self._render_notifications()
        self._render_continuity_controls()

    def _reply_notification(self, key: str, entry: Gtk.Entry) -> None:
        text = entry.get_text().strip()
        if not key:
            return
        if not text:
            self._toast("Escribe una respuesta primero")
            return
        entry.set_sensitive(False)

        def worker() -> None:
            try:
                ipc_call("notifications.reply", {"key": key, "text": text}, timeout=8.0)
                GLib.idle_add(lambda k=key, e=entry: self._on_notification_replied(k, e, None) or False)
            except Exception as exc:
                GLib.idle_add(lambda k=key, e=entry, err=str(exc): self._on_notification_replied(k, e, err) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _on_notification_replied(self, key: str, entry: Gtk.Entry, err: str | None) -> None:
        entry.set_sensitive(True)
        if err is not None:
            self._toast(f"Error enviando respuesta: {err}")
            return
        self._reply_drafts.pop(key, None)
        entry.set_text("")
        self._toast("Respuesta enviada")

    def _trigger_notification_action(self, key: str, action_id: str) -> None:
        if not key or not action_id:
            return

        def worker() -> None:
            try:
                ipc_call("notifications.action", {"key": key, "action_id": action_id}, timeout=8.0)
                self._toast("Acción ejecutada en el móvil")
            except Exception as exc:
                self._toast(f"No se pudo ejecutar la acción: {exc}")

        threading.Thread(target=worker, daemon=True).start()

    def _send_handoff_url(self) -> None:
        raw_url = self.entry_handoff_url.get_text().strip()
        if not raw_url:
            self._toast("Introduce una URL para abrir en el móvil")
            return
        url = f"https://{raw_url}" if ("://" not in raw_url and ":" not in raw_url.split("/")[0]) else raw_url

        def worker() -> None:
            try:
                ipc_call("handoff.open", {"url": url, "title": None}, timeout=8.0)
                GLib.idle_add(lambda: (self.entry_handoff_url.set_text(""), self._toast("Enlace abierto en Android"))[1] or False)
            except Exception as exc:
                self._toast(f"No se pudo enviar enlace: {exc}")

        threading.Thread(target=worker, daemon=True).start()

    def _open_handoff_url_locally(self, url: str) -> None:
        try:
            Gio.AppInfo.launch_default_for_uri(url, None)
            self._toast(f"Abriendo {url}")
            return
        except Exception:
            pass
        try:
            if webbrowser.open(url):
                self._toast(f"Abriendo {url}")
            else:
                self._toast(f"No se pudo abrir {url}")
        except Exception as exc:
            self._toast(f"Error abriendo enlace: {exc}")

    def _send_phone_media_control(self, action: str) -> None:
        def worker() -> None:
            try:
                ipc_call("phone.media_control", {"action": action}, timeout=6.0)
                try:
                    m_res = ipc_call("phone.media_status", {}, timeout=3.0)
                    if isinstance(m_res, dict):
                        GLib.idle_add(lambda m=m_res: self._on_continuity_loaded(None, m) or False)
                except Exception:
                    pass
            except Exception as exc:
                self._toast(f"Error multimedia ({action}): {exc}")

        threading.Thread(target=worker, daemon=True).start()

    def _toggle_find_phone(self) -> None:
        target_active = not self.find_phone_active

        def worker() -> None:
            try:
                res = ipc_call("device.find_phone", {"active": target_active, "duration_secs": 15}, timeout=6.0)
                actual = bool(res.get("active", target_active)) if isinstance(res, dict) else target_active
                GLib.idle_add(lambda a=actual: self._on_find_phone_updated(a) or False)
            except Exception as exc:
                self._toast(f"Error buscando móvil: {exc}")

        threading.Thread(target=worker, daemon=True).start()

    def _on_find_phone_updated(self, active: bool) -> None:
        self.find_phone_active = active
        self._render_continuity_controls()
        self._toast("Haciendo sonar el móvil…" if active else "Timbre detenido")

    def _upsert_transfer(self, tx: dict[str, Any]) -> None:
        if not isinstance(tx, dict):
            return
        tx_id = str(tx.get("id") or "")
        for idx, existing in enumerate(self.file_transfers):
            if tx_id and str(existing.get("id") or "") == tx_id:
                self.file_transfers[idx] = tx
                return
        self.file_transfers.insert(0, tx)
        self.file_transfers = self.file_transfers[:30]

    def _format_transfer_progress(self, transferred: int, size: int) -> str:
        if size >= 1024 * 1024:
            return f"{transferred / (1024 * 1024):.1f} / {size / (1024 * 1024):.1f} MB"
        return f"{self._format_bytes(transferred)} / {self._format_bytes(size)}"

    def _render_transfers(self) -> None:
        if not hasattr(self, "transfers_list"):
            return
        self._clear_listbox(self.transfers_list)
        if not self.file_transfers:
            self.transfers_list.append(
                Adw.ActionRow(
                    title="Sin transferencias recientes",
                    subtitle="Arrastra un archivo arriba o envía desde Android",
                )
            )
            return

        state_labels = {
            "transferring": "Transfiriendo",
            "completed": "Completado",
            "failed": "Error",
            "aborted": "Cancelado",
        }
        for tx in self.file_transfers:
            direction = str(tx.get("direction") or "outbound")
            dir_lbl = "Recibido" if direction == "inbound" else "Enviado"
            name = str(tx.get("name") or "archivo")
            size = max(0, int(tx.get("size") or 0))
            transferred = max(0, int(tx.get("transferred") or 0))
            state = str(tx.get("state") or "transferring")
            tx_path = str(tx.get("path") or "").strip()
            err = tx.get("error")

            pct = min(100, int((transferred * 100) / size)) if size > 0 else (100 if state == "completed" else 0)
            st_txt = f"{state_labels.get(state, state)} ({pct}%)" if state == "transferring" else state_labels.get(state, state)
            prog_txt = self._format_transfer_progress(transferred, size)
            subtitle = f"{dir_lbl} • {prog_txt} • {st_txt}"
            if isinstance(err, str) and err.strip():
                subtitle = f"{subtitle} — {err.strip()}"

            row = Adw.ActionRow(title=html.escape(name), subtitle=html.escape(subtitle))
            if direction == "inbound" and state == "completed" and tx_path:
                btn_open = Gtk.Button(label="Abrir", valign=Gtk.Align.CENTER)
                btn_open.add_css_class("sekai-btn")
                btn_open.connect("clicked", lambda _b, p=tx_path: self._open_local_path(p))
                btn_dir = Gtk.Button(label="Carpeta", valign=Gtk.Align.CENTER)
                btn_dir.add_css_class("sekai-btn")
                btn_dir.connect("clicked", lambda _b, p=tx_path: self._open_local_folder(p))
                row.add_suffix(btn_open)
                row.add_suffix(btn_dir)
            self.transfers_list.append(row)

    def _choose_files_to_send(self) -> None:
        dialog = Gtk.FileDialog(title="Enviar archivos al móvil")
        dialog.open_multiple(self, None, self._on_file_dialog_done)

    def _on_file_dialog_done(self, dialog: Gtk.FileDialog, res: Gio.AsyncResult) -> None:
        try:
            files = dialog.open_multiple_finish(res)
        except GLib.Error as exc:
            if exc.code != Gtk.DialogError.DISMISSED:
                self._toast(f"No se pudo abrir el selector: {exc.message}")
            return
        except Exception as exc:
            self._toast(f"No se pudo abrir el selector: {exc}")
            return
        if files is None:
            return
        for idx in range(files.get_n_items()):
            item = files.get_item(idx)
            p = item.get_path() if item is not None and hasattr(item, "get_path") else None
            if p and os.path.isfile(p):
                self._send_file_to_phone(p)

    def _on_files_dropped(self, _target: Gtk.DropTarget, value: Any, _x: float, _y: float) -> bool:
        self.file_drop_box.remove_css_class("sekai-drop-active")
        files: list[Any] = []
        if isinstance(value, Gdk.FileList):
            files = list(value.get_files())
        elif isinstance(value, Gio.File):
            files = [value]
        elif hasattr(value, "get_files"):
            files = list(value.get_files())
        elif hasattr(value, "get_path"):
            files = [value]

        sent_any = False
        for item in files:
            p = item.get_path() if hasattr(item, "get_path") else None
            if not p:
                continue
            if os.path.isdir(p):
                self._toast(f"Omitida carpeta: {Path(p).name} (solo archivos)")
                continue
            if os.path.isfile(p):
                sent_any = True
                self._send_file_to_phone(p)
        return sent_any

    def _send_file_to_phone(self, path: str) -> None:
        def worker() -> None:
            try:
                res = ipc_call("file.send", {"path": path}, timeout=15.0)
                if isinstance(res, dict):
                    GLib.idle_add(lambda r=res, p=path: self._on_file_send_started(r, p) or False)
                else:
                    self._toast(f"Enviando {Path(path).name}…")
            except Exception as exc:
                self._toast(f"Error enviando {Path(path).name}: {exc}")

        threading.Thread(target=worker, daemon=True).start()

    def _on_file_send_started(self, res: dict[str, Any], path: str) -> None:
        tx_id = str(res.get("transfer_id") or "")
        name = str(res.get("name") or Path(path).name)
        size = int(res.get("size") or 0)
        if not (tx_id and any(str(t.get("id") or "") == tx_id for t in self.file_transfers)):
            self._upsert_transfer(
                {
                    "id": tx_id,
                    "direction": "outbound",
                    "name": name,
                    "mime": "",
                    "size": size,
                    "transferred": 0,
                    "state": "transferring",
                    "path": path,
                    "error": None,
                }
            )
            self._render_transfers()
        self._toast(f"Enviando {name}…")

    def _open_local_path(self, path: str) -> None:
        p = Path(os.path.expanduser(path))
        if not p.exists():
            self._toast(f"El archivo no existe: {p}")
            return
        try:
            Gio.AppInfo.launch_default_for_uri(p.resolve().as_uri(), None)
            return
        except Exception:
            pass
        try:
            subprocess.Popen(["xdg-open", str(p)], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        except Exception as exc:
            self._toast(f"No se pudo abrir el archivo: {exc}")

    def _open_local_folder(self, path: str) -> None:
        folder = Path(os.path.expanduser(path)).parent
        if not folder.exists():
            self._toast(f"La carpeta no existe: {folder}")
            return
        try:
            Gio.AppInfo.launch_default_for_uri(folder.resolve().as_uri(), None)
            return
        except Exception:
            pass
        try:
            subprocess.Popen(["xdg-open", str(folder)], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        except Exception as exc:
            self._toast(f"No se pudo abrir la carpeta: {exc}")

    def _open_downloads_dir(self) -> None:
        raw = str(self.config_data.get("continuity", {}).get("downloads_dir") or "~/Downloads/Controid")
        dl = Path(os.path.expanduser(raw))
        try:
            dl.mkdir(parents=True, exist_ok=True)
        except Exception:
            pass
        self._open_local_path(str(dl))

    def _launch_universal_control_hud(self) -> None:
        ok, msg = launch_gui_detached("--control")
        if not ok:
            self._toast(f"No se pudo abrir Control Universal: {msg}")

    def _copy_hyprland_shortcut(self) -> None:
        disp = Gdk.Display.get_default()
        if disp is None:
            self._toast("No se pudo acceder al portapapeles")
            return
        disp.get_clipboard().set(HYPRLAND_CONTROL_SNIPPET)
        self._toast("Atajo de Hyprland copiado al portapapeles")

    def _send_remote_type(self) -> None:
        text = self.entry_remote_text.get_text()
        if not text:
            self._toast("Escribe algún texto para enviar")
            return
        self.entry_remote_text.set_text("")
        self.remote_pad_controller.enqueue("remote.type", {"text": text})
        self._toast("Texto enviado al móvil")

    def _on_remote_pad_toggled(self, btn: Gtk.ToggleButton) -> None:
        active = bool(btn.get_active())
        self.remote_pad_revealer.set_reveal_child(active)
        if active:
            btn.add_css_class("sekai-active")
            GLib.idle_add(lambda: (self.remote_pad.grab_focus(), False)[1])
        else:
            btn.remove_css_class("sekai-active")
            self.remote_pad_controller.reset_buttons()
            if self.remote_pad.has_focus():
                self.set_focus(None)

    # ------------------------------------------------------------------ Config & Discovery

    def _load_config_async(self) -> None:
        def worker() -> None:
            data: dict[str, Any] | None = None
            try:
                res = ipc_call("config.get", timeout=3.0)
                if isinstance(res, dict):
                    data = res
            except Exception:
                data = None
            if data is None:
                data = load_config_file()
            GLib.idle_add(lambda d=data: self._apply_loaded_config(d) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _apply_loaded_config(self, raw: dict[str, Any]) -> None:
        if isinstance(raw.get("last_error"), str) and raw["last_error"]:
            self._show_error(raw["last_error"])

        cfg = deep_merge_config(default_config(), raw)
        self.config_data = cfg
        dev, net, st, files_cfg, cont_cfg = cfg["device"], cfg["network"], cfg["streaming"], cfg["files"], cfg["continuity"]

        self._suppress_settings_dirty = True
        try:
            self.entry_mac.set_text(str(dev.get("mac_address", "")))
            self.entry_uuid.set_text(str(dev.get("service_uuid", DEFAULT_SERVICE_UUID)))
            self.entry_ssid.set_text(str(dev.get("hotspot_ssid", "")))

            pubkey = dev.get("peer_ed25519_pubkey_hex")
            self.row_pubkey.set_subtitle(
                f"Fijada: {pubkey[:16]}…{pubkey[-8:]}" if isinstance(pubkey, str) and pubkey.strip() else "Sin clave fijada aún (TOFU automático)"
            )

            mode = str(net.get("connection_mode", "auto")).lower()
            self.combo_mode.set_selected({"auto": 0, "lan": 1, "direct": 1, "hotspot": 2, "ble": 2}.get(mode, 0))
            self.switch_auto_connect_lan.set_active(bool(net.get("auto_connect_lan", True)))
            self.switch_auto_hotspot.set_active(bool(net.get("auto_hotspot", False)))
            self.switch_require_encryption.set_active(bool(net.get("require_encryption", True)))
            self.entry_direct_host.set_text(str(net.get("direct_host", "")))
            self.entry_gateway_ip.set_text(str(net.get("gateway_ip", "192.168.43.1")))
            self.spin_tcp_port.set_value(float(net.get("tcp_port", 55777)))
            self.spin_discovery_port.set_value(float(net.get("discovery_port", 55778)))
            self.spin_cooldown.set_value(float(net.get("reconnect_cooldown_secs", 30)))
            self.spin_retries.set_value(float(net.get("max_retries", 4)))
            self.spin_fps.set_value(float(st.get("max_fps", 60)))
            self.spin_bitrate.set_value(float(st.get("bitrate_mbps", 8)))
            codec_mime = str(st.get("codec_mime", "video/avc")).lower()
            self.combo_codec.set_selected(1 if ("hevc" in codec_mime or "265" in codec_mime) else 0)
            self.entry_mount_point.set_text(str(files_cfg.get("mount_point", "~/Controid")))
            self.switch_auto_mount.set_active(bool(files_cfg.get("auto_mount", True)))
            self.switch_notifications_enabled.set_active(bool(cont_cfg.get("notifications_enabled", True)))
            self.switch_auto_open_handoff.set_active(bool(cont_cfg.get("auto_open_handoff_urls", True)))
            self.switch_sync_phone_media.set_active(bool(cont_cfg.get("sync_phone_media", True)))
            self.switch_auto_copy_otp.set_active(bool(cont_cfg.get("auto_copy_otp", True)))
            self.switch_auto_pause_pc_media.set_active(bool(cont_cfg.get("auto_pause_pc_media", True)))
            self.switch_battery_alerts.set_active(bool(cont_cfg.get("battery_alerts", True)))
            self.entry_downloads_dir.set_text(str(cont_cfg.get("downloads_dir", "~/Downloads/Controid")))
        finally:
            self._suppress_settings_dirty = False

        self._render_status()

    def _gather_config_from_ui(self) -> dict[str, Any]:
        mode_val = {0: "auto", 1: "lan", 2: "hotspot"}.get(self.combo_mode.get_selected(), "auto")
        codec_val = "video/hevc" if self.combo_codec.get_selected() == 1 else "video/avc"
        return {
            "device": {
                "mac_address": self.entry_mac.get_text().strip().upper(),
                "service_uuid": self.entry_uuid.get_text().strip() or DEFAULT_SERVICE_UUID,
                "hotspot_ssid": self.entry_ssid.get_text().strip(),
                "peer_ed25519_pubkey_hex": self.config_data.get("device", {}).get("peer_ed25519_pubkey_hex"),
            },
            "network": {
                "connection_mode": mode_val,
                "auto_connect_lan": bool(self.switch_auto_connect_lan.get_active()),
                "auto_hotspot": bool(self.switch_auto_hotspot.get_active()),
                "require_encryption": bool(self.switch_require_encryption.get_active()),
                "direct_host": self.entry_direct_host.get_text().strip(),
                "gateway_ip": self.entry_gateway_ip.get_text().strip() or "192.168.43.1",
                "tcp_port": int(self.spin_tcp_port.get_value()),
                "discovery_port": int(self.spin_discovery_port.get_value()),
                "reconnect_cooldown_secs": int(self.spin_cooldown.get_value()),
                "max_retries": int(self.spin_retries.get_value()),
            },
            "streaming": {"max_fps": int(self.spin_fps.get_value()), "bitrate_mbps": int(self.spin_bitrate.get_value()), "codec_mime": codec_val},
            "files": {"mount_point": self.entry_mount_point.get_text().strip() or "~/Controid", "auto_mount": bool(self.switch_auto_mount.get_active())},
            "continuity": {
                "notifications_enabled": bool(self.switch_notifications_enabled.get_active()),
                "auto_open_handoff_urls": bool(self.switch_auto_open_handoff.get_active()),
                "sync_phone_media": bool(self.switch_sync_phone_media.get_active()),
                "auto_copy_otp": bool(self.switch_auto_copy_otp.get_active()),
                "auto_pause_pc_media": bool(self.switch_auto_pause_pc_media.get_active()),
                "battery_alerts": bool(self.switch_battery_alerts.get_active()),
                "downloads_dir": self.entry_downloads_dir.get_text().strip() or "~/Downloads/Controid",
            },
        }

    def _save_config_async(self) -> None:
        cfg = self._gather_config_from_ui()

        def worker() -> None:
            try:
                if socket_path().exists():
                    updated = ipc_call("config.set", cfg, timeout=6.0)
                    if isinstance(updated, dict):
                        GLib.idle_add(lambda u=updated: self._apply_loaded_config(u) or False)
                    self._toast("Ajustes guardados y aplicados en el demonio")
                else:
                    save_config_file(cfg)
                    GLib.idle_add(lambda c=cfg: self._apply_loaded_config(c) or False)
                    self._toast("Ajustes guardados en config.toml")
            except Exception as exc:
                self._toast(f"Error guardando ajustes: {exc}")

        threading.Thread(target=worker, daemon=True).start()

    def _reset_peer_pubkey(self) -> None:
        self.config_data["device"]["peer_ed25519_pubkey_hex"] = None
        self._save_config_async()

    def _load_paired_devices_initial(self) -> None:
        def worker() -> None:
            paired = get_paired_bt_devices()
            GLib.idle_add(lambda d=paired: self._render_ble_devices(d, initial=True) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _scan_ble_devices(self) -> None:
        self._toast("Escaneando BLE durante 8 segundos…")

        def worker() -> None:
            merged: dict[str, dict[str, Any]] = {d["mac_address"]: d for d in get_paired_bt_devices()}
            try:
                res = ipc_call("pair.discover", {"timeout_secs": 8}, timeout=15.0)
                if isinstance(res, dict) and isinstance(res.get("devices"), list):
                    for item in res["devices"]:
                        mac = str(item.get("mac_address") or item.get("mac") or "").upper()
                        if not mac:
                            continue
                        prev = merged.get(mac, {})
                        merged[mac] = {
                            "mac_address": mac,
                            "name": item.get("name") or item.get("alias") or prev.get("name"),
                            "paired": bool(item.get("paired", prev.get("paired", False))),
                            "connected": bool(item.get("connected", False)),
                        }
            except Exception as exc:
                self._toast(f"Escaneo IPC falló ({exc}); mostrando emparejados")

            devices = sorted(merged.values(), key=lambda x: (not x.get("paired", False), not x.get("connected", False), x.get("mac_address", "")))
            GLib.idle_add(lambda d=devices: self._render_ble_devices(d, initial=False) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _render_ble_devices(self, devices: list[dict[str, Any]], initial: bool = False) -> None:
        child = self.ble_devices_list.get_first_child()
        while child is not None:
            nxt = child.get_next_sibling()
            self.ble_devices_list.remove(child)
            child = nxt

        if not devices:
            self.ble_devices_list.append(Adw.ActionRow(title="Ningún dispositivo encontrado", subtitle="Empareja el teléfono por Bluetooth o escanea"))
            return

        for dev in devices:
            mac = str(dev.get("mac_address", ""))
            name = dev.get("name") or "(Sin nombre)"
            badges = [b for b, f in (("Emparejado", dev.get("paired")), ("Conectado", dev.get("connected"))) if f]
            row = Adw.ActionRow(title=html.escape(f"{name}{' — ' + ', '.join(badges) if badges else ''}"), subtitle=html.escape(mac))
            pick = Gtk.Button(label="Seleccionar", valign=Gtk.Align.CENTER)
            pick.add_css_class("sekai-btn")
            pick.connect("clicked", lambda _b, m=mac: self._select_device_mac(m))
            row.add_suffix(pick)
            self.ble_devices_list.append(row)

        if not initial:
            self._toast(f"Encontrados {len(devices)} dispositivo(s)")

    def _select_device_mac(self, mac: str) -> None:
        self.entry_mac.set_text(mac)
        self._toast(f"MAC {mac} seleccionada — pulsa 'Guardar y aplicar'")

    def _on_pick_saved_ssid(self, anchor_btn: Gtk.Button) -> None:
        ssids = get_saved_wifi_ssids()
        if not ssids:
            self._toast("No se encontraron perfiles Wi-Fi guardados")
            return
        popover = Gtk.Popover()
        popover.set_parent(anchor_btn)
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4, margin_top=6, margin_bottom=6, margin_start=6, margin_end=6)
        for ssid in ssids[:12]:
            btn = Gtk.Button(label=ssid)
            btn.add_css_class("flat")
            btn.connect("clicked", lambda _b, s=ssid, pop=popover: (self.entry_ssid.set_text(s), pop.popdown()))
            box.append(btn)
        popover.set_child(box)
        popover.popup()

    def _discover_lan_devices(self, anchor_btn: Gtk.Button) -> None:
        anchor_btn.set_sensitive(False)
        self._toast("Buscando dispositivos en Wi-Fi LAN…")

        def worker() -> None:
            devices: list[dict[str, str]] = []
            err_msg: str | None = None
            try:
                res = ipc_call("lan.discover", {"timeout_secs": 3}, timeout=8.0)
                raw_devices = res.get("devices") if isinstance(res, dict) else None
                if isinstance(raw_devices, list):
                    seen_ips: set[str] = set()
                    for item in raw_devices:
                        if not isinstance(item, dict):
                            continue
                        ip = str(item.get("ip") or item.get("host") or "").strip()
                        if not ip or ip in seen_ips:
                            continue
                        seen_ips.add(ip)
                        name = str(item.get("name") or item.get("device_name") or item.get("hostname") or "Móvil Android").strip() or "Móvil Android"
                        devices.append({"name": name, "ip": ip})
            except Exception as exc:
                err_msg = str(exc)

            GLib.idle_add(lambda d=devices, e=err_msg: self._on_lan_devices_discovered(anchor_btn, d, e) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _on_lan_devices_discovered(self, anchor_btn: Gtk.Button, devices: list[dict[str, str]], err_msg: str | None) -> None:
        anchor_btn.set_sensitive(True)
        if err_msg is not None:
            self._toast(f"No se pudo buscar en Wi-Fi LAN ({err_msg}). Abre Controid en Android en el mismo Wi-Fi.")
            return
        if not devices:
            self._toast("No se encontró ningún móvil en Wi-Fi LAN — abre Controid en Android en el mismo Wi-Fi")
            return
        if len(devices) == 1:
            peer = devices[0]
            self.entry_direct_host.set_text(peer["ip"])
            self._toast(f"Detectado {peer['name']} en {peer['ip']} — pulsa 'Guardar y aplicar'")
            return

        popover = Gtk.Popover()
        popover.set_parent(anchor_btn)
        popover.connect("closed", lambda pop: GLib.idle_add(lambda p=pop: (p.unparent(), False)[1]))
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=4, margin_top=6, margin_bottom=6, margin_start=6, margin_end=6)
        for peer in devices:
            btn = Gtk.Button(label=f"{peer['name']} ({peer['ip']})")
            btn.add_css_class("flat")
            btn.connect(
                "clicked",
                lambda _b, p=peer, pop=popover: (
                    self.entry_direct_host.set_text(p["ip"]),
                    pop.popdown(),
                    self._toast(f"Seleccionado {p['name']} en {p['ip']} — pulsa 'Guardar y aplicar'"),
                ),
            )
            box.append(btn)
        popover.set_child(box)
        popover.popup()

    def _detect_lan_ip_via_adb(self) -> None:
        def worker() -> None:
            ip, msg = detect_adb_phone_lan_ip()
            if ip:
                GLib.idle_add(lambda v=ip: self.entry_direct_host.set_text(v) or False)
            self._toast(msg)

        threading.Thread(target=worker, daemon=True).start()

    # ------------------------------------------------------------------ Systemd & Diagnostics

    def _refresh_systemd_status(self) -> None:
        def worker() -> None:
            if has_systemd_user():
                rc_act, act, _ = run_cmd(["systemctl", "--user", "is-active", SERVICE_NAME], timeout=2.5)
                rc_ena, ena, _ = run_cmd(["systemctl", "--user", "is-enabled", SERVICE_NAME], timeout=2.5)
                text = f"Estado: {act or ('activo' if rc_act == 0 else 'inactivo')} | Arranque: {ena or ('habilitado' if rc_ena == 0 else 'deshabilitado')}"
                title = SERVICE_NAME
            else:
                rc_pg, _, _ = run_cmd(["pgrep", "-x", "controidd"], timeout=2.0)
                active = rc_pg == 0 or socket_path().exists()
                text = f"Proceso: {'activo' if active else 'inactivo'} | Autostart XDG: {'habilitado' if autostart_desktop_path().is_file() else 'deshabilitado'}"
                title = "controidd (sin systemd)"

            GLib.idle_add(lambda t=title, s=text: (self.row_systemd.set_title(t), self.row_systemd.set_subtitle(s))[1] or False)

        threading.Thread(target=worker, daemon=True).start()

    def _spawn_daemon_detached(self) -> tuple[bool, str]:
        exe = resolve_controid_bin("controidd")
        if not exe:
            return False, "No se encontró el binario controidd"
        log_file = daemon_log_path()
        log_file.parent.mkdir(parents=True, exist_ok=True)
        try:
            with log_file.open("ab") as fh:
                subprocess.Popen([exe], stdin=subprocess.DEVNULL, stdout=fh, stderr=fh, start_new_session=True)
            return True, f"controidd iniciado (log en {log_file})"
        except Exception as exc:
            return False, f"No se pudo iniciar controidd: {exc}"

    def _run_systemd_action(self, action: str) -> None:
        def worker() -> None:
            if has_systemd_user():
                args = ["systemctl", "--user", "enable", "--now", SERVICE_NAME] if action == "enable" else ["systemctl", "--user", action, SERVICE_NAME]
                rc, out, err = run_cmd(args, timeout=8.0)
                self._toast(f"systemd: {action} ejecutado" if rc == 0 else f"Error systemd ({action}): {err or out}")
            else:
                if action == "start":
                    _, msg = self._spawn_daemon_detached()
                    self._toast(msg)
                elif action == "stop":
                    rc, _, err = run_cmd(["pkill", "-TERM", "-x", "controidd"], timeout=4.0)
                    self._toast("controidd detenido" if rc in (0, 1) else f"Error: {err}")
                elif action == "restart":
                    run_cmd(["pkill", "-TERM", "-x", "controidd"], timeout=4.0)
                    time.sleep(0.6)
                    _, msg = self._spawn_daemon_detached()
                    self._toast(msg)
                elif action == "enable":
                    desktop = autostart_desktop_path()
                    if desktop.is_file():
                        desktop.unlink()
                        self._toast("Autostart XDG deshabilitado")
                    else:
                        exe = resolve_controid_bin("controidd") or "controidd"
                        desktop.parent.mkdir(parents=True, exist_ok=True)
                        desktop.write_text(f"[Desktop Entry]\nType=Application\nName=Controid Daemon\nExec={exe}\nTerminal=false\nX-GNOME-Autostart-enabled=true\n", encoding="utf-8")
                        self._toast(f"Autostart XDG habilitado en {desktop}")

            self._refresh_systemd_status()
            time.sleep(0.6)
            self._refresh_status_once()

        threading.Thread(target=worker, daemon=True).start()

    def _launch_tray(self) -> None:
        rc, _, _ = run_cmd(["pgrep", "-x", "controid-tray"], timeout=2.0)
        if rc == 0:
            self._toast("La bandeja controid-tray ya está activa")
            return
        exe = shutil.which("controid-tray") or str(Path.home() / ".local" / "bin" / "controid-tray")
        try:
            subprocess.Popen([exe], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
            self._toast("Bandeja iniciada")
        except Exception as exc:
            self._toast(f"No se pudo iniciar controid-tray: {exc}")

    def _refresh_diagnostics(self) -> None:
        cfg_snapshot = json.loads(json.dumps(self.config_data))

        def worker() -> None:
            checks, detected_ip = collect_diagnostics(cfg_snapshot)
            GLib.idle_add(lambda c=checks, ip=detected_ip: self._render_diagnostics(c, ip) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _render_diagnostics(self, checks: list[tuple[str, str, bool]], detected_ip: str | None) -> None:
        child = self.diag_list.get_first_child()
        while child is not None:
            nxt = child.get_next_sibling()
            self.diag_list.remove(child)
            child = nxt
        for title, detail, ok in checks:
            row = Adw.ActionRow(title=html.escape(title), subtitle=html.escape(detail))
            badge = Gtk.Image.new_from_icon_name("emblem-ok-symbolic" if ok else "dialog-warning-symbolic")
            badge.set_valign(Gtk.Align.CENTER)
            row.add_prefix(badge)
            self.diag_list.append(row)
        if detected_ip and not self.entry_direct_host.get_text().strip():
            self.entry_direct_host.set_text(detected_ip)

    def _launch_android_app_adb(self) -> None:
        def worker() -> None:
            rc, out, err = run_cmd(["adb", "shell", "am", "start", "-n", "com.controid/.MainActivity"], timeout=5.0)
            self._toast("App abierta en el móvil" if rc == 0 else f"Error ADB: {err or out}")

        threading.Thread(target=worker, daemon=True).start()

    def _append_event_log(self, msg: str) -> None:
        stamp = datetime.now().strftime("%H:%M:%S")
        self.event_log_lines.append(f"[{stamp}] {msg}")
        self.event_log_lines = self.event_log_lines[-80:]
        self._update_logs_buffer()

    def _refresh_journal(self) -> None:
        def worker() -> None:
            if has_systemd_user() and shutil.which("journalctl"):
                rc, out, err = run_cmd(["journalctl", "--user", "-u", SERVICE_NAME, "-n", "60", "--no-pager", "-o", "short-iso"], timeout=4.0)
                text = out if rc == 0 else (err or "journalctl no disponible")
            else:
                log_file = daemon_log_path()
                text = ("\n".join(log_file.read_text(encoding="utf-8", errors="replace").splitlines()[-60:]) or f"{log_file} está vacío") if log_file.is_file() else f"Log en {log_file}"
            GLib.idle_add(lambda t=text: self._set_journal_text(t) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _set_journal_text(self, journal_text: str) -> None:
        self._last_journal = journal_text
        self._update_logs_buffer()

    def _update_logs_buffer(self) -> None:
        ev_block = "\n".join(self.event_log_lines) if self.event_log_lines else "(Sin eventos IPC recientes)"
        j_block = getattr(self, "_last_journal", "")
        self.logs_view.get_buffer().set_text(f"=== Eventos IPC en vivo ===\n{ev_block}\n\n=== Servicio / Demonio (últimas 60 líneas) ===\n{j_block}")


class UniversalControlWindow(Adw.ApplicationWindow):
    """Compact standalone floating HUD for low-latency pointer, keyboard, and quick Android control."""

    def __init__(self, app: "UniversalControlApp") -> None:
        super().__init__(application=app, title="Control Universal Controid")
        self._app = app
        self.set_icon_name("controid")
        self.set_size_request(360, 330)
        self.set_default_size(460, 390)
        self.add_css_class("sekai-window")

        self.theme: SekaiResolvedTheme = app.theme or resolve_sekai_theme("mono", True)
        self.daemon_online = False
        self.is_connected = False
        self._stop_flag = threading.Event()

        root_overlay = Gtk.Overlay()
        root_overlay.add_css_class("sekai-root")
        self.backdrop = SekaiBackdropCanvas(self.theme)
        root_overlay.set_child(self.backdrop)

        self.toast_overlay = Adw.ToastOverlay()
        toolbar = Adw.ToolbarView()
        toolbar.set_top_bar_style(Adw.ToolbarStyle.FLAT)
        self.toast_overlay.set_child(toolbar)
        root_overlay.add_overlay(self.toast_overlay)
        self.set_content(root_overlay)

        header = Adw.HeaderBar()
        header.add_css_class("sekai-headerbar")
        header.set_show_end_title_buttons(True)
        header.set_title_widget(Adw.WindowTitle(title="Control Universal", subtitle="Controid"))

        self.status_badge = Gtk.Label(label="◆ Comprobando")
        self.status_badge.add_css_class("sekai-chip")
        header.pack_start(self.status_badge)

        btn_panel = Gtk.Button(label="Panel", tooltip_text="Abrir Centro de Control completo")
        btn_panel.add_css_class("sekai-btn")
        btn_panel.connect("clicked", lambda _b: self._open_main_panel())
        header.pack_end(btn_panel)
        toolbar.add_top_bar(header)

        content = Gtk.Box(
            orientation=Gtk.Orientation.VERTICAL,
            spacing=8,
            margin_top=4,
            margin_bottom=10,
            margin_start=12,
            margin_end=12,
        )

        info_bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=8)
        self.lbl_coords = Gtk.Label(label="Cursor: 32768, 32768", xalign=0.0, hexpand=True)
        self.lbl_coords.add_css_class("caption")
        self.lbl_coords.add_css_class("sekai-muted")
        self.lbl_btn_state = Gtk.Label(label="Botón: —", xalign=1.0)
        self.lbl_btn_state.add_css_class("caption")
        self.lbl_btn_state.add_css_class("sekai-muted")
        info_bar.append(self.lbl_coords)
        info_bar.append(self.lbl_btn_state)
        content.append(info_bar)

        self.pad = Gtk.DrawingArea(vexpand=True)
        self.pad.set_size_request(320, 180)
        self.pad_controller = RemoteControlPadController(
            self.pad,
            lambda: self.theme,
            is_active=lambda: self.is_connected,
            right_click_back=True,
            on_escape=self.close,
            on_state_changed=self._update_pad_telemetry_labels,
            on_error=lambda err: self._toast(f"Error de control remoto: {err}"),
            idle_hint="Haz clic en el área táctil para capturar teclado",
            active_hint="Cursor y teclado activos (Esc para cerrar HUD)",
        )
        content.append(self.pad)

        quick_flow = Gtk.FlowBox(
            selection_mode=Gtk.SelectionMode.NONE,
            row_spacing=6,
            column_spacing=6,
            homogeneous=False,
            min_children_per_line=3,
            max_children_per_line=7,
            hexpand=True,
        )
        self.quick_action_buttons: list[Gtk.Button] = []
        for label, method, params in (
            ("Atrás", "input.key", {"key": "back"}),
            ("Inicio", "input.key", {"key": "home"}),
            ("Recientes", "input.key", {"key": "recents"}),
            ("Bloquear", "input.key", {"key": "power"}),
            ("Vol-", "phone.media_control", {"action": "volume_down"}),
            ("Vol+", "phone.media_control", {"action": "volume_up"}),
        ):
            btn = Gtk.Button(label=label)
            btn.add_css_class("sekai-btn")
            btn.connect("clicked", lambda _b, m=method, p=params: self._send_quick_command(m, p))
            self.quick_action_buttons.append(btn)
            quick_flow.append(Gtk.FlowBoxChild(child=btn, focusable=False))

        self.btn_right_click_back = Gtk.ToggleButton(label="Clic der. = Atrás", active=True)
        self.btn_right_click_back.add_css_class("sekai-btn-pill")
        self.btn_right_click_back.add_css_class("sekai-active")
        self.btn_right_click_back.connect("toggled", self._on_right_click_back_toggled)
        quick_flow.append(Gtk.FlowBoxChild(child=self.btn_right_click_back, focusable=False))
        content.append(quick_flow)

        text_bar = Gtk.Box(orientation=Gtk.Orientation.HORIZONTAL, spacing=6)
        self.entry_quick_text = Gtk.Entry(placeholder_text="Enviar texto UTF-8 al móvil…", hexpand=True)
        self.entry_quick_text.connect("activate", lambda _e: self._send_quick_text())
        self.btn_quick_send = Gtk.Button(label="Enviar")
        self.btn_quick_send.add_css_class("suggested-action")
        self.btn_quick_send.connect("clicked", lambda _b: self._send_quick_text())
        text_bar.append(self.entry_quick_text)
        text_bar.append(self.btn_quick_send)
        content.append(text_bar)

        footer = Gtk.Label(
            label="Clic der.: Atrás • Rueda: Scroll • Esc: Cerrar • Atajo: controid control --toggle",
            xalign=0.5,
            wrap=True,
            wrap_mode=Pango.WrapMode.WORD_CHAR,
        )
        footer.add_css_class("caption")
        footer.add_css_class("sekai-muted")
        content.append(footer)

        toolbar.set_content(content)
        self.connect("close-request", self._on_close_request)

        self._render_connection_state()
        self._poll_status_once()
        GLib.timeout_add_seconds(3, self._periodic_poll)

    def _toast(self, message: str) -> None:
        GLib.idle_add(lambda m=message: self.toast_overlay.add_toast(Adw.Toast.new(m)) or False)

    def _open_main_panel(self) -> None:
        ok, msg = launch_gui_detached()
        if not ok:
            self._toast(f"No se pudo abrir el Panel: {msg}")

    def _on_right_click_back_toggled(self, btn: Gtk.ToggleButton) -> None:
        enabled = bool(btn.get_active())
        self.pad_controller.right_click_back = enabled
        if enabled:
            btn.add_css_class("sekai-active")
        else:
            btn.remove_css_class("sekai-active")
        self.pad.grab_focus()

    def _send_quick_command(self, method: str, params: dict[str, Any]) -> None:
        self.pad_controller.enqueue(method, params)
        self.pad.grab_focus()

    def _send_quick_text(self) -> None:
        text = self.entry_quick_text.get_text()
        if not text:
            self.pad.grab_focus()
            return
        self.entry_quick_text.set_text("")
        self.pad_controller.enqueue("remote.type", {"text": text})
        self.pad.grab_focus()

    def _update_pad_telemetry_labels(self) -> None:
        x_norm, y_norm = self.pad_controller.last_pos
        self.lbl_coords.set_text(f"Cursor: {x_norm}, {y_norm}")
        self.lbl_btn_state.set_text(f"Botón: {self.pad_controller.last_action_label}")

    def _periodic_poll(self) -> bool:
        if self._stop_flag.is_set():
            return False
        self._poll_status_once()
        return True

    def _poll_status_once(self) -> None:
        def worker() -> None:
            try:
                res = ipc_call("device.status", timeout=2.0)
                online = isinstance(res, dict)
                connected = online and str(res.get("state", "idle")) == "connected"
            except Exception:
                online = False
                connected = False
            if not self._stop_flag.is_set():
                GLib.idle_add(lambda o=online, c=connected: self._apply_connection_state(o, c) or False)

        threading.Thread(target=worker, daemon=True).start()

    def _apply_connection_state(self, online: bool, connected: bool) -> None:
        self.daemon_online = online
        self.is_connected = connected
        self._render_connection_state()

    def _render_connection_state(self) -> None:
        if self.is_connected:
            self.status_badge.set_text("◆ Conectado")
            self.status_badge.remove_css_class("sekai-chip")
            self.status_badge.add_css_class("sekai-chip-accent")
            self.pad_controller.disconnected_notice = None
        else:
            self.status_badge.set_text("◆ Desconectado")
            self.status_badge.remove_css_class("sekai-chip-accent")
            self.status_badge.add_css_class("sekai-chip")
            self.pad_controller.disconnected_notice = (
                "Demonio controidd detenido" if not self.daemon_online else "Teléfono Android desconectado"
            )
        for btn in self.quick_action_buttons:
            btn.set_sensitive(self.is_connected)
        self.entry_quick_text.set_sensitive(self.is_connected)
        self.btn_quick_send.set_sensitive(self.is_connected)
        self.pad.queue_draw()

    def _on_close_request(self, _win: Gtk.Window) -> bool:
        self._stop_flag.set()
        self.pad_controller.shutdown()
        if getattr(self._app, "hud_window", None) is self:
            self._app.hud_window = None
        return False


class UniversalControlApp(Adw.Application):
    """Dedicated standalone application for the floating Universal Control HUD."""

    def __init__(self) -> None:
        super().__init__(
            application_id=CONTROL_APP_ID,
            flags=Gio.ApplicationFlags.HANDLES_COMMAND_LINE,
        )
        self.hud_window: UniversalControlWindow | None = None
        self.theme: SekaiResolvedTheme | None = None
        self.css_provider: Gtk.CssProvider | None = None

    def do_startup(self) -> None:
        Adw.Application.do_startup(self)
        Gtk.Window.set_default_icon_name("controid")
        load_config_file()
        self.theme, self.css_provider = apply_sekai_css()

    def do_activate(self) -> None:
        if self.hud_window is None:
            self.hud_window = UniversalControlWindow(self)
        self.hud_window.present()
        GLib.idle_add(lambda: (self.hud_window.pad.grab_focus(), False)[1] if self.hud_window is not None else False)

    def do_command_line(self, command_line: Gio.ApplicationCommandLine) -> int:
        args = list(command_line.get_arguments())
        if "--toggle" in args and self.hud_window is not None and self.hud_window.get_visible():
            self.hud_window.close()
            return 0
        if self.hud_window is None:
            self.hud_window = UniversalControlWindow(self)
        self.hud_window.present()
        GLib.idle_add(lambda: (self.hud_window.pad.grab_focus(), False)[1] if self.hud_window is not None else False)
        return 0


class ControidApp(Adw.Application):
    def __init__(self, initial_tab: Optional[str] = None) -> None:
        super().__init__(application_id=APP_ID, flags=Gio.ApplicationFlags.FLAGS_NONE)
        self.initial_tab = initial_tab

    def do_startup(self) -> None:
        Adw.Application.do_startup(self)
        Gtk.Window.set_default_icon_name("controid")

    def do_activate(self) -> None:
        win = self.get_active_window()
        if win is None:
            win = ControidWindow(self, initial_tab=self.initial_tab)
        elif self.initial_tab:
            win.view_stack.set_visible_child_name(self.initial_tab)
        win.present()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Controid Control Center GUI")
    parser.add_argument("--check", action="store_true", help="Verifica GTK4/Libadwaita y lectura de configuración sin abrir ventana")
    parser.add_argument(
        "--tab",
        choices=("panel", "clipboard", "continuity", "settings", "diagnostics"),
        default=None,
        help="Pestaña inicial al abrir la ventana",
    )
    parser.add_argument("--control", action="store_true", help="Abre el HUD flotante independiente de Control Universal")
    parser.add_argument("--toggle", action="store_true", help="Alterna (abre o cierra) el HUD flotante de Control Universal")
    args, unknown = parser.parse_known_args(argv)
    if args.check:
        cfg = load_config_file()
        print(
            json.dumps(
                {
                    "gtk_version": f"{Gtk.get_major_version()}.{Gtk.get_minor_version()}",
                    "adw_version": f"{Adw.get_major_version()}.{Adw.get_minor_version()}",
                    "config_path": str(config_path()),
                    "socket_exists": socket_path().exists(),
                    "connection_mode": cfg["network"]["connection_mode"],
                    "palettes": len(SEKAI_PALETTES),
                    "supports_universal_control_hud": True,
                }
            )
        )
        return 0

    if args.control:
        app = UniversalControlApp()
        return app.run([sys.argv[0], *(["--toggle"] if args.toggle else []), *unknown])

    app = ControidApp(initial_tab=args.tab)
    return app.run([sys.argv[0], *unknown])


if __name__ == "__main__":
    raise SystemExit(main())
