#!/usr/bin/env python3
"""A real Chromium allows Aidash Desktop to use the account that is signed in to it.

The server, its database and the sign-in are real (`acceptance_stack`). The browser only gets the
cookies of a session that already exists, as it has them when the app opens the consent page.
"""

import argparse
import os
import subprocess

from acceptance_stack import ROOT, Stack


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", required=True, help="the aidash program, with manage beside it")
    with Stack(parser.parse_args().binary, "desktop") as stack:
        cookies = stack.person("ann").session.cookies
        subprocess.run(["node", "web/desktop-tests/consent-browser.mjs", stack.base], cwd=ROOT, check=True, timeout=90,
                       env={**os.environ, "AIDASH_E2E_SESSION": cookies["aidash-session"], "AIDASH_E2E_CSRF": cookies["aidash-csrf"]})


if __name__ == "__main__":
    main()
