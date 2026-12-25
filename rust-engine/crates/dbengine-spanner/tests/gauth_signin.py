"""Signs in with Google's own library (`google-auth`) and prints the headers it would send.

The cross-check of the driver's sign-in: the test `google_auth_sends_what_the_driver_sends`
(src/signin_tests.rs) runs it against its token server with the same credential file and compares
what each sent. Needs `pip install google-auth requests`; not part of CI.

    TABLEX_GAUTH_PYTHON=/path/to/venv/bin/python cargo test -p dbengine-spanner -- --ignored google_auth
"""

import json
import sys

from google.auth.transport.requests import Request
from google.oauth2 import credentials, service_account


def main(path, scopes):
    with open(path, encoding="utf-8") as file:
        info = json.load(file)
    if info["type"] == "service_account":
        creds = service_account.Credentials.from_service_account_info(info, scopes=scopes)
    else:
        creds = credentials.Credentials.from_authorized_user_info(info)
        # The library always uses Google's endpoint for this type; the test's server is elsewhere.
        creds._token_uri = info["token_uri"]
    creds.refresh(Request())
    headers = {}
    creds.apply(headers)
    print(json.dumps(headers))


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2:])
