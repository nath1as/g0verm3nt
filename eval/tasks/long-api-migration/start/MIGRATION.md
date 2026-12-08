# Settings API migration

`legacy.py` (positional dict configs) is deprecated and is being removed. `core.py` is its replacement.
Every module in this directory (`m01_*.py` .. `m14_*.py`) still uses the old API.

| old (`legacy`)                        | new (`core`)                                 |
|---------------------------------------|----------------------------------------------|
| `make_cfg(name, currency, ...)` dict  | `Settings(name=..., currency=..., ...)`      |
| `cfg["key"]`, `cfg_get(cfg, "key")`   | `settings.key`                               |
| `fmt_money(cfg, amount)`              | `money(amount, settings)`                    |
| `clip_list(cfg, items)`               | `clip(items, settings)`                      |
| `pad_name(cfg, text, width)`          | `pad(text, settings, width)`                 |
| `ratio(cfg, denominator, numerator)`  | `ratio(numerator, denominator, settings)`    |
| `join_tags(cfg, extra)`               | `tag_line(extra, settings)`                  |
| `check(condition, cfg, message)`      | `require(settings, condition, message)`      |

Public functions in the modules keep their names and their other arguments; only the config argument changes
from the old dict to a `Settings` object. Functions that call each other pass the config along.
