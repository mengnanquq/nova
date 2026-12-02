"""让单测能直接 import driver 下的纯函数模块。"""

from __future__ import annotations

import pathlib
import sys

HERE = pathlib.Path(__file__).resolve().parent
DRIVER = HERE.parent / "driver"
FIXTURE = HERE.parent.parent / "native-smoke" / "fixture"
for path in (HERE, DRIVER, FIXTURE):
    if str(path) not in sys.path:
        sys.path.insert(0, str(path))
