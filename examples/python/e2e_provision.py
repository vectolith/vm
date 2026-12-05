"""Provision one instance through the HTTP API and wait for readiness.

Usage:
    VECTOLITH_API_KEY=... python3 examples/python/e2e_provision.py [subject]
"""

import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from vectl_client import Vectl  # noqa: E402


def main():
    api_key = os.environ.get("VECTOLITH_API_KEY")
    base_url = os.environ.get("VECTOLITH_BASE_URL", "http://127.0.0.1:8080")
    subject = sys.argv[1] if len(sys.argv) > 1 else "acct_demo"
    client = Vectl(base_url, api_key)

    readiness = client.ready()
    print("readiness:", readiness)
    if readiness.get("status") != "ready":
        raise SystemExit("service is not ready")

    key = f"demo-{int(time.time())}"
    accepted = client.create_instance(
        subject, key, vcpus=1, memory_mib=512, disk_gib=8
    )
    instance_id = accepted["instance"]["id"]
    operation_id = accepted["operation"]["id"]
    print("accepted instance:", instance_id, "operation:", operation_id)

    instance, operation = client.wait_for(subject, instance_id, operation_id)
    print("instance state:", instance["state"])
    print("operation status:", operation["status"])
    print("instances for subject:", [i["id"] for i in client.list_instances(subject)])
    print("operations:", [(o["kind"], o["status"]) for o in client.list_operations(subject)])


if __name__ == "__main__":
    main()
