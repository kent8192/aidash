"""Aidash Script SDK — thin client over the App API (#1655, #1866, #1657)."""

from . import agent, data, events, log, model, tools
from .client import AidashError, AppClient, GraphQLError, SchemaValidationError, get_client
from .help_topics import TOPICS, get_help as help
from .me import me
from .notify import notify

__all__ = [
    "AidashError",
    "AppClient",
    "GraphQLError",
    "SchemaValidationError",
    "TOPICS",
    "agent",
    "data",
    "events",
    "get_client",
    "help",
    "log",
    "me",
    "model",
    "notify",
    "tools",
]
