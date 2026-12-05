"""Dependency-free client for the VECTOLITH VM tenant API."""

import json
import time
import urllib.error
import urllib.request


class VectlError(RuntimeError):
    def __init__(self, status, code, body):
        super().__init__(f"{status} {code}: {body}")
        self.status = status
        self.code = code
        self.body = body


class Vectl:
    def __init__(self, base_url="http://127.0.0.1:8080", api_key=None, timeout=30):
        if not api_key:
            raise ValueError("api_key is required")
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key
        self.timeout = timeout

    def _call(self, method, path, payload=None):
        data = None if payload is None else json.dumps(payload).encode()
        headers = {"x-api-key": self.api_key, "accept": "application/json"}
        if data is not None:
            headers["content-type"] = "application/json"
        request = urllib.request.Request(
            self.base_url + path, data=data, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(request, timeout=self.timeout) as response:
                body = response.read().decode()
                return json.loads(body) if body else None
        except urllib.error.HTTPError as error:
            body = error.read().decode()
            try:
                code = json.loads(body).get("error", "unknown_error")
            except ValueError:
                code = "unknown_error"
            raise VectlError(error.code, code, body) from None

    def ready(self):
        try:
            return self._call("GET", "/health/ready")
        except VectlError as error:
            return {"status": "blocked", "http_status": error.status}

    def create_instance(self, external_subject, idempotency_key, vcpus, memory_mib, disk_gib, guest_os="linux"):
        payload = {
            "external_subject": external_subject,
            "idempotency_key": idempotency_key,
            "spec": {
                "guest_os": guest_os,
                "resources": {
                    "vcpus": vcpus,
                    "memory_mib": memory_mib,
                    "disk_capacity_bytes": disk_gib * 1024 ** 3,
                },
            },
        }
        return self._call("POST", "/v1/instances", payload)

    def list_instances(self, external_subject):
        return self._call("GET", f"/v1/tenants/{external_subject}/instances")

    def get_instance(self, external_subject, instance_id):
        return self._call("GET", f"/v1/tenants/{external_subject}/instances/{instance_id}")

    def get_operation(self, external_subject, operation_id):
        return self._call("GET", f"/v1/tenants/{external_subject}/operations/{operation_id}")

    def list_operations(self, external_subject, instance_id=None):
        if instance_id:
            path = f"/v1/tenants/{external_subject}/instances/{instance_id}/operations"
        else:
            path = f"/v1/tenants/{external_subject}/operations"
        return self._call("GET", path)

    def wait_for(self, external_subject, instance_id, operation_id, states=("ready",), timeout=900, interval=5):
        deadline = time.time() + timeout
        last = None
        while time.time() < deadline:
            instance = self.get_instance(external_subject, instance_id)
            operation = self.get_operation(external_subject, operation_id)
            last = (instance, operation)
            if instance["state"] in states:
                return instance, operation
            if operation["status"] == "failed":
                raise VectlError(200, "operation_failed", json.dumps(operation))
            time.sleep(interval)
        raise TimeoutError(f"instance did not reach {states}: {last}")
