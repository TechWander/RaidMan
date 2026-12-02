#!/usr/bin/env python3
import json
import os
import sys
import urllib.error
import urllib.parse
import urllib.request

BASE_URL = os.environ["RAIDMAN_E2E_URL"].rstrip("/")
USERNAME = os.environ["RAIDMAN_E2E_USER"]
PASSWORD = os.environ["RAIDMAN_E2E_PASSWORD"]
TOKEN = ""
CHECKS = 0


def check(condition, message):
    global CHECKS
    CHECKS += 1
    if not condition:
        raise AssertionError(message)


def request(method, path, body=None, expected=200, authenticated=True):
    headers = {"Accept": "application/json"}
    data = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body).encode("utf-8")
    if authenticated and TOKEN:
        headers["Authorization"] = f"Bearer {TOKEN}"
    req = urllib.request.Request(BASE_URL + path, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=15) as response:
            status = response.status
            payload = response.read().decode("utf-8")
            content_type = response.headers.get("Content-Type", "")
    except urllib.error.HTTPError as error:
        status = error.code
        payload = error.read().decode("utf-8")
        content_type = error.headers.get("Content-Type", "")
    if status != expected:
        raise AssertionError(f"{method} {path}: expected HTTP {expected}, got {status}: {payload}")
    if "application/json" in content_type:
        return json.loads(payload)
    return payload


def command_ok(output):
    check(output["exit_code"] == 0, f"命令失败: {output}")


def post(path, body, expected=200):
    return request("POST", path, body, expected)


def main():
    global TOKEN
    health = request("GET", "/health", authenticated=False)
    check(health["status"] == "ok", "健康检查失败")

    html = request("GET", "/arrays/md0", authenticated=False)
    check('<div id="app"></div>' in html, "SPA 直接路由未返回前端页面")

    request("GET", "/api/arrays", expected=401, authenticated=False)
    post("/api/auth/login", {"username": USERNAME, "password": "wrong-password"}, expected=401)
    login = post("/api/auth/login", {"username": USERNAME, "password": PASSWORD})
    TOKEN = login["access_token"]
    check(login["token_type"] == "bearer", "登录未返回 Bearer token")
    check(request("GET", "/api/auth/me")["username"] == USERNAME, "当前用户信息错误")

    capabilities = request("GET", "/api/capabilities")
    check(capabilities["backend"] == "simulation", "E2E 未运行在模拟后端")
    check(capabilities["features"]["jwt_authentication"], "JWT 能力未启用")

    command_ok(post("/api/arrays/create", {
        "array": "/dev/md0", "level": "raid1", "devices": ["/dev/sda", "/dev/sdb"], "run": True,
    }))
    arrays = request("GET", "/api/arrays")
    check(any(item["path"] == "/dev/md0" for item in arrays), "创建后未发现阵列")

    diagnostics = request("GET", "/api/arrays/md0/diagnostics")["diagnostics"]
    check(any(item["code"] == "HEALTHY" for item in diagnostics), "健康阵列诊断错误")
    examined = request("GET", "/api/arrays/md0/examine?device=%2Fdev%2Fsda")
    command_ok(examined)
    check("/dev/sda:" in examined["stdout"], "Examine 未使用规范设备路径")

    command_ok(post("/api/arrays/md0/manage", {"action": "fail", "device": "/dev/sdb"}))
    diagnostics = request("GET", "/api/arrays/md0/diagnostics")["diagnostics"]
    degraded = next(item for item in diagnostics if item["code"] == "DEGRADED")
    check(any("/dev/sdb" in evidence for evidence in degraded["evidence"]), "诊断未定位故障盘")

    recovery_input = {"array": "md0", "replacement": "/dev/sdc", "verify_only": False}
    recovery = post("/api/recovery/plan", recovery_input)
    check(recovery["feasible"], "降级 RAID1 应可制定恢复计划")
    check(any("--add" in command for command in recovery["commands"]), "恢复计划缺少成员重建")
    for output in post("/api/recovery/execute", recovery_input):
        command_ok(output)
    command_ok(post("/api/arrays/md0/manage", {"action": "remove", "device": "/dev/sdb"}))
    diagnostics = request("GET", "/api/arrays/md0/diagnostics")["diagnostics"]
    check(not any(item["code"] == "DEGRADED" for item in diagnostics), "重建后仍报告降级")

    unsupported = post("/api/migrations/plan", {
        "array": "md0", "target_level": "raid5", "additional_disks": ["/dev/sdd", "/dev/sde"],
        "backup_file": "/tmp/raidman-backup",
    })
    check(not unsupported["feasible"], "RAID1 → RAID5 在线重塑应被安全拒绝")
    check(not unsupported["commands"], "不支持的迁移不应生成命令")

    command_ok(post("/api/arrays/create", {
        "array": "/dev/md1", "level": "raid5", "devices": ["/dev/sda", "/dev/sdb", "/dev/sdc"], "run": True,
    }))
    migration_input = {
        "array": "md1", "target_level": "raid6", "additional_disks": ["/dev/sdd"],
        "backup_file": "/tmp/raidman-backup",
    }
    migration = post("/api/migrations/plan", migration_input)
    check(migration["feasible"], "RAID5 → RAID6 应可制定在线迁移计划")
    check(migration["commands"][0][:2] == ["--grow", "/dev/md1"], "迁移命令未使用位置参数指定阵列")
    check("--array" not in migration["commands"][0], "迁移命令误用了会被解释为 --array-size 的 --array")
    check("--add" in migration["commands"][0], "迁移计划缺少新增磁盘")
    check("--continue" not in migration["commands"][0], "新迁移不应误用 --continue")
    for output in post("/api/migrations/execute", migration_input):
        command_ok(output)
    migrated = request("GET", "/api/arrays/md1")
    check(migrated["level"] == "raid6" and len(migrated["members"]) == 4, "在线迁移结果不正确")

    command_ok(post("/api/arrays/build", {
        "array": "/dev/md2", "level": "raid1", "devices": ["/dev/sda", "/dev/sdb"], "run": True,
    }))
    command_ok(post("/api/arrays/md0/stop", {"force": False}))
    check(not any(item["name"] == "md0" for item in request("GET", "/api/arrays")), "停止后阵列仍被列为活动")
    command_ok(post("/api/arrays/assemble", {
        "array": "/dev/md0", "devices": ["/dev/sda", "/dev/sdc"], "run": True,
    }))
    check(any(item["name"] == "md0" for item in request("GET", "/api/arrays")), "装配后未恢复活动阵列")

    command_ok(post("/api/arrays/create", {
        "array": "/dev/md3", "level": "raid1", "devices": ["/dev/sda1", "/dev/sdb1"], "run": True,
    }))

    bound = post("/api/slots/bind", {"selector": "/dev/sda", "slot": "A1"})
    check(bound["identity"] == "SERIAL-A", "盘位绑定未使用序列号身份")
    resolved = request("GET", "/api/slots/resolve?selector=A1")
    check(resolved["path"] == "/dev/sda", "盘位解析失败")
    mappings = request("GET", "/api/slots")
    check(any(item["status"] == "slot_changed" for item in mappings), "盘位槽位变化状态错误")

    specs = [
        {"disk": "/dev/sda", "label": "data-a1", "size_mib": 1024, "type_code": "0xFD00"},
        {"disk": "/dev/sda", "label": "data-a2", "size_mib": 1024, "type_code": "0xFD00"},
    ]
    partition = post("/api/partitions/plan", specs)
    check([item["device"] for item in partition["partitions"]] == ["/dev/sda1", "/dev/sda2"], "分区规划错误")
    post("/api/partitions/apply", {"specs": specs, "confirm_destructive": False}, expected=400)
    simulated = post("/api/partitions/apply", {"specs": specs, "confirm_destructive": True})
    check(simulated and all(item["stdout"].startswith("[simulation]") for item in simulated), "模拟分区应用未隔离系统命令")

    command_ok(post("/api/mdadm/execute", {"args": ["--help"]}))
    audit = request("GET", "/api/audit")
    actions = {event["action"] for event in audit}
    check({"login", "create", "recovery", "migration", "partition-apply"}.issubset(actions), "审计日志不完整")
    post("/api/auth/logout", {})

    print(f"API E2E 通过: {CHECKS} 项检查")


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"API E2E 失败: {error}", file=sys.stderr)
        raise
