"""Shared opaque-box E2E test library exports."""
from __future__ import annotations

from .client import ApiClient, ApiError, HttpResponse
from .fixtures import BencodeError, CmpluginPackage, NEGATIVE_CMPLUGIN_KINDS, TorrentFixture, bencode_decode, bencode_encode, build_cmplugin, build_dishonest_torrent, build_malformed_torrent, build_negative_cmplugin, build_negative_length_torrent, build_overflow_torrent, build_plugin_toml, build_torrent_bytes, build_ui_asset_bundle, load_fixture_wasm
from .instance import InstanceSupervisor, allocate_free_port, default_binary_path, find_repo_root
from .mocks import MockObscuraCdpServer, MockPtSiteServer, MockQbitServer
from .stub_server import SelfTestStubServer

__all__ = [
    "ApiClient",
    "ApiError",
    "BencodeError",
    "CmpluginPackage",
    "HttpResponse",
    "InstanceSupervisor",
    "MockObscuraCdpServer",
    "MockPtSiteServer",
    "MockQbitServer",
    "NEGATIVE_CMPLUGIN_KINDS",
    "SelfTestStubServer",
    "TorrentFixture",
    "allocate_free_port",
    "bencode_decode",
    "bencode_encode",
    "build_cmplugin",
    "build_dishonest_torrent",
    "build_malformed_torrent",
    "build_negative_cmplugin",
    "build_negative_length_torrent",
    "build_overflow_torrent",
    "build_plugin_toml",
    "build_torrent_bytes",
    "build_ui_asset_bundle",
    "default_binary_path",
    "find_repo_root",
    "load_fixture_wasm",
]
