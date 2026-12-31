#!/usr/bin/env python3
"""AT-SPI2 helper for HARNESS-S Linux platform backend.

Prints JSON to stdout. Paths are child-index paths rooted at the AT-SPI desktop
(`[app_index, child_index, ...]`), so any node returned by `tree`/`find` can be
passed straight back to `click`/`set_value`/`focus`.
"""
from __future__ import annotations

import argparse
import json
import sys

try:
    import pyatspi
except Exception as error:  # pragma: no cover - system dependency
    sys.stderr.write(f"AT-SPI недоступен: {error}. Нужен пакет python3-pyatspi (apt install python3-pyatspi).\n")
    sys.exit(2)


def state_names(node):
    try:
        states = node.getState()
        result = []
        for state in states.getStates():
            name = pyatspi.stateToString(state)
            if name:
                result.append(name)
        return sorted(set(result))
    except Exception:
        return []


def has_state(node, state):
    try:
        return node.getState().contains(state)
    except Exception:
        return False


def bounds(node):
    try:
        component = node.queryComponent()
        extents = component.getExtents(pyatspi.DESKTOP_COORDS)
        return {"x": int(extents.x), "y": int(extents.y), "w": int(extents.width), "h": int(extents.height)}
    except Exception:
        return None


def node_info(node, path):
    try:
        role = node.getRoleName()
    except Exception:
        role = "unknown"
    try:
        name = node.name or ""
    except Exception:
        name = ""
    try:
        count = node.childCount
    except Exception:
        count = 0
    return {
        "path": path,
        "role": role,
        "name": name,
        "states": state_names(node),
        "bounds": bounds(node),
        "children_count": count,
    }


def desktop():
    return pyatspi.Registry.getDesktop(0)


def app_is_active(app):
    if has_state(app, pyatspi.STATE_ACTIVE):
        return True
    # Some toolkits mark the active state on the toplevel window instead of the app.
    try:
        for index in range(min(app.childCount, 12)):
            child = app.getChildAtIndex(index)
            if child is None:
                continue
            if has_state(child, pyatspi.STATE_ACTIVE):
                return True
            try:
                for j in range(min(child.childCount, 12)):
                    grand = child.getChildAtIndex(j)
                    if grand is not None and has_state(grand, pyatspi.STATE_ACTIVE):
                        return True
            except Exception:
                continue
    except Exception:
        pass
    return False


def select_app(args):
    """Return (app_index, app) or raise ValueError."""
    desk = desktop()
    if getattr(args, "pid", None):
        for index in range(desk.childCount):
            app = desk.getChildAtIndex(index)
            if app is None:
                continue
            try:
                if app.get_process_id() == args.pid:
                    return index, app
            except Exception:
                continue
        raise ValueError(f"приложение с pid {args.pid} не найдено в AT-SPI")
    if getattr(args, "app", None):
        needle = args.app.lower()
        exact = None
        partial = None
        for index in range(desk.childCount):
            app = desk.getChildAtIndex(index)
            if app is None:
                continue
            try:
                name = (app.name or "").lower()
            except Exception:
                name = ""
            if name == needle and exact is None:
                exact = (index, app)
            elif needle in name and partial is None:
                partial = (index, app)
        if exact is not None:
            return exact
        if partial is not None:
            return partial
        raise ValueError(f"приложение «{args.app}» не найдено в AT-SPI")
    for index in range(desk.childCount):
        app = desk.getChildAtIndex(index)
        if app is not None and app_is_active(app):
            return index, app
    raise ValueError("активное приложение не найдено через AT-SPI; укажи app или pid")


def walk_app(app_index, app, depth_limit, max_nodes, match=None, regex=None):
    nodes = []
    truncated = False
    root_path = [app_index]

    def matches(info):
        if match is None:
            return True
        text = f"{info['name']} {info['role']}".lower()
        if regex is not None:
            return regex.search(text) is not None
        return match in text

    def visit(node, path, depth):
        nonlocal truncated
        if len(nodes) >= max_nodes:
            truncated = True
            return
        info = node_info(node, path)
        if matches(info):
            nodes.append(info)
        # Always walk children up to the depth limit, even if the node itself did not match.
        if depth >= depth_limit:
            return
        try:
            count = node.childCount
        except Exception:
            count = 0
        for i in range(count):
            if len(nodes) >= max_nodes:
                truncated = True
                return
            try:
                child = node.getChildAtIndex(i)
            except Exception:
                continue
            if child is None:
                continue
            visit(child, path + [i], depth + 1)

    visit(app, root_path, 0)
    return nodes, truncated


def parse_path(raw):
    parts = [part for part in raw.replace(" ", "").split(",") if part != ""]
    if not parts:
        raise ValueError("path пуст: нужен список индексов, например 3,0,1")
    try:
        return [int(part) for part in parts]
    except ValueError as error:
        raise ValueError(f"path должен состоять из целых чисел: {raw}") from error


def resolve_path(raw):
    path = parse_path(raw)
    node = desktop()
    for index in path:
        if node is None:
            break
        try:
            node = node.getChildAtIndex(index)
        except Exception as error:
            raise ValueError(f"узел по пути {path} недоступен: {error}") from error
    if node is None:
        raise ValueError(f"узел по пути {path} не найден")
    return path, node


def node_description(path, node):
    info = node_info(node, path)
    return info


def main():
    parser = argparse.ArgumentParser(prog="atspi_helper.py")
    sub = parser.add_subparsers(dest="command", required=True)

    apps = sub.add_parser("apps")
    apps.add_argument("--active", action="store_true")

    for name in ("tree", "find"):
        p = sub.add_parser(name)
        p.add_argument("--app")
        p.add_argument("--pid", type=int)
        p.add_argument("--front", action="store_true")
        p.add_argument("--depth", type=int, default=3)
        p.add_argument("--max-nodes", dest="max_nodes", type=int, default=2000)
        if name == "find":
            p.add_argument("--query", required=True)
            p.add_argument("--regex", action="store_true")
            p.add_argument("--limit", type=int, default=20)

    click = sub.add_parser("click")
    click.add_argument("--path", required=True)

    set_value = sub.add_parser("set_value")
    set_value.add_argument("--path", required=True)
    set_value.add_argument("--value", required=True)

    focus = sub.add_parser("focus")
    focus.add_argument("--path", required=True)

    menu_list = sub.add_parser("menu_list")
    menu_list.add_argument("--app")
    menu_list.add_argument("--pid", type=int)
    menu_list.add_argument("--front", action="store_true")
    menu_list.add_argument("--depth", type=int, default=6)
    menu_list.add_argument("--max-nodes", dest="max_nodes", type=int, default=4000)

    menu_click = sub.add_parser("menu_click")
    menu_click.add_argument("--path-titles", dest="path_titles", required=True, help="JSON array of titles")
    menu_click.add_argument("--app")
    menu_click.add_argument("--pid", type=int)
    menu_click.add_argument("--front", action="store_true")

    args = parser.parse_args()

    try:
        if args.command == "apps":
            desk = desktop()
            rows = []
            for index in range(desk.childCount):
                app = desk.getChildAtIndex(index)
                if app is None:
                    continue
                try:
                    pid = app.get_process_id()
                except Exception:
                    pid = 0
                try:
                    name = app.name or ""
                except Exception:
                    name = ""
                info = {
                    "index": index,
                    "name": name,
                    "pid": pid,
                    "role": app.getRoleName(),
                    "children": app.childCount,
                    "active": app_is_active(app),
                }
                if args.active and not info["active"]:
                    continue
                rows.append(info)
            print(json.dumps({"apps": rows}, ensure_ascii=False))
            return 0

        if args.command in ("tree", "find"):
            index, app = select_app(args)
            depth = max(0, min(args.depth, 8))
            max_nodes = max(1, min(args.max_nodes, 5000))
            if args.command == "tree":
                nodes, truncated = walk_app(index, app, depth, max_nodes)
                payload = {"app": app.name or "", "pid": app.get_process_id(), "nodes": nodes, "truncated": truncated}
            else:
                import re

                pattern = re.compile(args.query, re.IGNORECASE) if args.regex else None
                needle = None if args.regex else args.query.lower()
                scan_budget = max(200, min(args.max_nodes * 4, 10000))
                nodes, truncated = walk_app(index, app, depth, scan_budget, match=needle, regex=pattern)
                limit = max(1, min(args.limit, 200))
                payload = {
                    "app": app.name or "",
                    "pid": app.get_process_id(),
                    "nodes": nodes[:limit],
                    "total": len(nodes),
                    "truncated": truncated or len(nodes) > limit,
                }
            print(json.dumps(payload, ensure_ascii=False))
            return 0

        if args.command == "click":
            path, node = resolve_path(args.path)
            try:
                action = node.queryAction()
            except Exception:
                raise ValueError(f"у узла {path} ({node.getRoleName()}) нет интерфейса Action")
            count = action.nActions
            if count <= 0:
                raise ValueError(f"у узла {path} нет доступных действий")
            names = []
            chosen = 0
            for i in range(count):
                try:
                    label = action.getName(i)
                except Exception:
                    label = ""
                names.append(label)
            lowered = [label.lower() for label in names]
            for preferred in ("press", "click", "activate", "open", "toggle"):
                if preferred in lowered:
                    chosen = lowered.index(preferred)
                    break
            action.doAction(chosen)
            print(json.dumps({"ok": True, "action": names[chosen] if names else str(chosen), "node": node_description(path, node)}, ensure_ascii=False))
            return 0

        if args.command == "set_value":
            path, node = resolve_path(args.path)
            errors = []
            try:
                editable = node.queryEditableText()
                editable.setTextContents(args.value)
                print(json.dumps({"ok": True, "method": "editable", "node": node_description(path, node)}, ensure_ascii=False))
                return 0
            except Exception as error:
                errors.append(str(error))
            try:
                value = node.queryValue()
                value.currentValue = float(args.value)
                print(json.dumps({"ok": True, "method": "value", "node": node_description(path, node)}, ensure_ascii=False))
                return 0
            except Exception as error:
                errors.append(str(error))
            raise ValueError(f"у узла {path} нет EditableText/Value: {'; '.join(errors)}")

        if args.command == "focus":
            path, node = resolve_path(args.path)
            try:
                node.queryComponent().grabFocus()
            except Exception as error:
                raise ValueError(f"узел {path} не принимает фокус: {error}")
            print(json.dumps({"ok": True, "node": node_description(path, node)}, ensure_ascii=False))
            return 0

        if args.command == "menu_list":
            # Prefer the app's own menu bar if it exposes one through AT-SPI.
            index, app = select_app(args)
            nodes, truncated = walk_app(index, app, max(1, min(args.depth, 8)), args.max_nodes)
            menus = [n for n in nodes if n["role"] in ("menu", "menu item", "check menu item", "radio menu item", "menu bar")]
            if menus:
                print(json.dumps({"app": app.name or "", "menus": menus, "truncated": truncated}, ensure_ascii=False))
                return 0
            raise ValueError(
                f"у приложения «{app.name or ''}» меню через AT-SPI не читается: глобальное меню Cinnamon недоступно через AT-SPI"
            )

        if args.command == "menu_click":
            titles = json.loads(args.path_titles)
            if not isinstance(titles, list) or not titles:
                raise ValueError("path_titles должен быть непустым JSON-массивом названий")
            index, app = select_app(args)
            nodes, _ = walk_app(index, app, 8, 5000)
            wanted = [str(title).lower() for title in titles]
            # Depth-first order from walk_app matches menu hierarchy; match last title first,
            # then require earlier titles to appear as name prefixes of ancestors.
            candidates = []
            for node in nodes:
                if node["role"] in ("menu item", "check menu item", "radio menu item") and node["name"].lower() == wanted[-1]:
                    path = node["path"]
                    candidates.append(node)
            if not candidates:
                raise ValueError(f"пункт меню «{titles[-1]}» не найден через AT-SPI")
            if len(candidates) > 1 and len(wanted) > 1:
                raise ValueError(f"пункт меню «{titles[-1]}» неоднозначен: {len(candidates)} совпадений")
            chosen = candidates[0]
            _, resolved = resolve_path(",".join(str(i) for i in chosen["path"]))
            try:
                action = resolved.queryAction()
                action.doAction(0)
            except Exception as error:
                raise ValueError(f"не удалось нажать пункт меню: {error}")
            print(json.dumps({"ok": True, "clicked": chosen["name"], "path": chosen["path"]}, ensure_ascii=False))
            return 0

        raise ValueError(f"неизвестная команда {args.command}")
    except ValueError as error:
        sys.stderr.write(str(error) + "\n")
        return 1
    except Exception as error:
        sys.stderr.write(f"AT-SPI ошибка: {error}\n")
        return 1


if __name__ == "__main__":
    sys.exit(main())
