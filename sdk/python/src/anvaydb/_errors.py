from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any


class AnvayError(Exception):
    """Any failure of a request."""


class RequestTimeout(AnvayError):
    """No complete answer in time. A capture may still have been stored."""


class ConnectionFailed(AnvayError):
    """The server could not be reached, or the connection broke."""


class ApiError(AnvayError):
    """The server refused the request, or its answer could not be understood."""

    def __init__(self, status: int, code: str, message: str, details: dict[str, Any]) -> None:
        super().__init__(f"{status} {code}: {message}")
        self.status = status
        self.code = code
        self.message = message
        self.details = details


class InvalidRequest(ApiError):
    """The request breaks a rule, so sending it again cannot help."""


class AccessDenied(ApiError):
    """The token is not valid, or it does not allow this."""


class NotFound(ApiError):
    """No such event, or none that the caller may see."""


class Conflict(ApiError):
    """The request contradicts an earlier one."""

    @property
    def existing_event_id(self) -> str | None:
        """The event stored earlier under the same key with another payload."""
        value = self.details.get("existing_event_id")
        return value if isinstance(value, str) else None

    @property
    def revision(self) -> int | None:
        """The present revision of the claim, if the conflict is about a fact."""
        value = self.details.get("revision")
        return value if isinstance(value, int) else None


class Unavailable(ApiError):
    """The server cannot answer now. The same request may work later."""


def from_answer(status: int, body: Any) -> ApiError:
    known = body if isinstance(body, dict) else {}
    details = known.get("details")
    kinds: dict[int, type[ApiError]] = {
        401: AccessDenied,
        403: AccessDenied,
        404: NotFound,
        409: Conflict,
        503: Unavailable,
    }
    kind = kinds.get(status, InvalidRequest if 400 <= status < 500 else ApiError)
    return kind(
        status,
        str(known.get("error_code", "UNKNOWN")),
        str(known.get("message", "the answer is not from AnvayDB")),
        details if isinstance(details, dict) else {},
    )


@contextmanager
def not_understood() -> Iterator[None]:
    """For reading a successful answer, which may lack what it should have."""
    try:
        yield
    except (KeyError, TypeError, ValueError, AttributeError) as error:
        raise ApiError(200, "UNKNOWN", "the answer is not from AnvayDB", {}) from error
