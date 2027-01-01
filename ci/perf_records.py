"""JSON codec for the typed records of the perf harness.

Reading: `JsonObject` is a typed cursor over one decoded object. Every accessor
returns the requested type or None, and its `need_*` form raises instead, so
malformed input is rejected where it is read. Writing: `to_json` turns a record into JSON values, in field order.

A dataclass field can tune its JSON form through `field(metadata=...)`:

- `JSON_KEY`: the key to write instead of the field name.
- `OMIT_NONE`: leave the key out when the value is None.
- `FLATTEN`: write the nested record's keys into this object.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from dataclasses import Field, dataclass, fields, is_dataclass
from enum import Enum
from typing import TypeAlias, TypeVar

JsonValue: TypeAlias = (
    "None | bool | int | float | str | list[JsonValue] | dict[str, JsonValue]"
)

JSON_KEY = "json_key"
OMIT_NONE = "json_omit_none"
FLATTEN = "json_flatten"


class JsonShapeError(ValueError):
    """The text is valid JSON of the wrong shape."""


@dataclass(frozen=True, slots=True)
class JsonObject:
    """Typed reads over one decoded JSON object."""

    members: Mapping[str, JsonValue]

    def keys(self) -> set[str]:
        return set(self.members)

    def has(self, key: str) -> bool:
        return key in self.members

    def value(self, key: str) -> JsonValue:
        return self.members.get(key)

    def text(self, key: str) -> str | None:
        value = self.members.get(key)
        return value if isinstance(value, str) else None

    def integer(self, key: str) -> int | None:
        value = self.members.get(key)
        return value if type(value) is int else None

    def number(self, key: str) -> int | float | None:
        value = self.members.get(key)
        if isinstance(value, bool) or not isinstance(value, (int, float)):
            return None
        return value

    def flag(self, key: str) -> bool | None:
        value = self.members.get(key)
        return value if isinstance(value, bool) else None

    def child(self, key: str) -> JsonObject | None:
        value = self.members.get(key)
        return JsonObject(value) if isinstance(value, dict) else None

    def items(self, key: str) -> list[JsonValue] | None:
        value = self.members.get(key)
        return value if isinstance(value, list) else None

    def texts(self, key: str) -> list[str] | None:
        """The string array at `key`, or None when any element is not a string."""
        value = self.members.get(key)
        if not isinstance(value, list):
            return None
        strings = [item for item in value if isinstance(item, str)]
        return strings if len(strings) == len(value) else None

    def children(self, key: str) -> list[JsonObject] | None:
        """The object array at `key`, or None when any element is not an object."""
        value = self.members.get(key)
        if not isinstance(value, list):
            return None
        objects = [JsonObject(item) for item in value if isinstance(item, dict)]
        return objects if len(objects) == len(value) else None

    def need_text(self, key: str) -> str:
        return _needed(key, "a string", self.text(key))

    def need_integer(self, key: str) -> int:
        return _needed(key, "an integer", self.integer(key))

    def need_number(self, key: str) -> int | float:
        return _needed(key, "a number", self.number(key))

    def need_flag(self, key: str) -> bool:
        return _needed(key, "a boolean", self.flag(key))

    def need_child(self, key: str) -> JsonObject:
        return _needed(key, "an object", self.child(key))

    def need_texts(self, key: str) -> list[str]:
        return _needed(key, "a string array", self.texts(key))

    def need_children(self, key: str) -> list[JsonObject]:
        return _needed(key, "an object array", self.children(key))


_T = TypeVar("_T")


def _needed(key: str, expected: str, value: _T | None) -> _T:
    if value is None:
        raise JsonShapeError(f"JSON field {key!r} must be {expected}")
    return value


def parse_json_object(text: str) -> JsonObject:
    decoded = json.loads(text)
    if not isinstance(decoded, dict):
        raise JsonShapeError("expected a JSON object")
    return JsonObject(decoded)


def _members(record: object, record_fields: tuple[Field[object], ...]) -> JsonObject:
    members: dict[str, JsonValue] = {}
    for item in record_fields:
        encoded = to_json(getattr(record, item.name))
        if encoded is None and item.metadata.get(OMIT_NONE):
            continue
        if item.metadata.get(FLATTEN) and isinstance(encoded, dict):
            members.update(encoded)
            continue
        members[str(item.metadata.get(JSON_KEY, item.name))] = encoded
    return JsonObject(members)


def to_json(value: object) -> JsonValue:
    """Encode records, enums and containers as plain JSON values."""
    if isinstance(value, JsonObject):
        return dict(value.members)
    if isinstance(value, Enum):
        return to_json(value.value)
    if is_dataclass(value) and not isinstance(value, type):
        return dict(_members(value, fields(value)).members)
    if isinstance(value, Mapping):
        return {str(to_json(key)): to_json(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [to_json(item) for item in value]
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    raise TypeError(f"{type(value).__name__} has no JSON form")


def dump_record(value: object) -> str:
    """The on-disk form of every perf report: sorted, indented, one trailing newline."""
    return json.dumps(to_json(value), indent=2, sort_keys=True) + "\n"
