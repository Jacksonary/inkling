"""Shared helpers for the Inkling QA test suite.

The test modules under ``tests/qa`` are discovered as top-level modules, so
sibling helpers are imported as ``from lib.<module> import ...``. Keep this
package free of import-time side effects: the checkers it loads have their own
path setup.
"""
