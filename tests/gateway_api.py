#!/usr/bin/env python3
"""Exercise live Gateway API reconciliation on a task-owned Kubernetes namespace."""
import argparse
import contextlib
import http.client
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid

from e2e import free_port
from kubernetes import DATA_PLANE, resource, workload

ROOT = Path(__file__).resolve().parents[1]
GV = "gateway.networking.k8s.io/v1"


def main():
    parser=argparse.ArgumentParser()
    parser.add_argument("--kubeconfig",required=True)
    parser.add_argument("--image",required=True)
    parser.add_argument("--namespace")
    options=parser.parse_args()
    namespace=options.namespace or "eg-api-"+uuid.uuid4().hex[:8]
    command=["kubectl","--kubeconfig",options.kubeconfig,"-n",namespace]

    def kubectl(*args,body=None):
        result=subprocess.run(command+list(args),input=body,text=True,timeout=120,capture_output=True)
        if result.returncode:
            raise RuntimeError(result.stderr or result.stdout)
        return result.stdout

    def apply(*items):
        kubectl("apply","-f","-",body=json.dumps({"apiVersion":"v1","kind":"List","items":items}))

    kubectl("create","namespace",namespace)
    print("Namespace",namespace,flush=True)
    gateway_source=(ROOT/"deployments/kubernetes/gateway-api.yaml").read_text().replace(
        "resourceNames: [easegress]","resourceNames: [easegress-v3-api]").replace(
        "name: easegress-gateway-class","name: easegress-v3-api-class").replace(
        "  name: easegress\n","  name: easegress-v3-api\n")
    kubectl("apply", "-f", "-", body=gateway_source)
    kubectl("create","clusterrolebinding","eg-v3-class-"+namespace,"--clusterrole=easegress-v3-api-class",
            "--serviceaccount="+namespace+":easegress-gateway-api")
    backend={"apiVersion":"v1","kind":"ConfigMap","metadata":{"name":"fixture"},
             "data":{"index.html":"served by HTTPRoute","exact":"exact HTTPRoute"}}
    apply(backend,*workload("backend","rust:1.95-bookworm",["-m","http.server","8080","--directory","/content"],
                            8080,[("fixture","/content")],["python3"]))
    listener={"name":"http","port":80,"protocol":"HTTP","hostname":"*.example.test"}
    apply(resource("Gateway","test",{"gatewayClassName":"easegress-v3-api","listeners":[listener]},GV))
    route=resource("HTTPRoute","traffic",{
        "parentRefs":[{"name":"test","sectionName":"http"}],"hostnames":["app.example.test"],
        "rules":[{"matches":[{"path":{"type":"PathPrefix","value":"/"},"method":"GET"}],
                  "backendRefs":[{"name":"backend","port":8080}]}]},GV)
    apply(route)
    gateway=(ROOT/"deployments/kubernetes/gateway.yaml").read_text().split("apiVersion: apps/v1",1)[1]
    gateway="apiVersion: apps/v1"+gateway
    gateway=gateway.replace("serviceAccountName: easegress","serviceAccountName: easegress-gateway-api").replace(
        "image: easegress:v3-acceptance",f"image: {options.image}")
    gateway=gateway.replace("            - --kubernetes-snapshot\n            - $(POD_NAMESPACE)/active\n"
                            "            - --redis-url-env\n            - EASEGRESS_REDIS_URL\n",
                            "            - --kubernetes-gateway\n            - $(POD_NAMESPACE)/test\n")
    gateway=gateway.replace('            - name: EASEGRESS_REDIS_URL\n'
                            '              valueFrom:\n                secretKeyRef:\n'
                            '                  name: easegress-redis\n                  key: url\n','')
    kubectl("apply","-f","-",body=gateway)
    for name in ("backend","easegress"):
        kubectl("rollout","status",f"deployment/{name}","--timeout=100s")

    @contextlib.contextmanager
    def forwarded():
        port=free_port()
        with tempfile.TemporaryFile() as logs:
            process=subprocess.Popen(command+["port-forward","service/easegress",f"{port}:19081"],
                                     stdout=logs,stderr=logs)
            try:
                for _ in range(100):
                    logs.seek(0)
                    if b"Forwarding from" in logs.read():
                        break
                    time.sleep(.1)
                else:
                    raise RuntimeError("Kubernetes service forwarding failed")
                yield port
            finally:
                process.terminate()
                process.wait(timeout=10)

    with forwarded() as port:
        def fetch(path,host="app.example.test",method="GET"):
            connection=http.client.HTTPConnection("127.0.0.1",port,timeout=5)
            try:
                connection.request(method,path,headers={"host":host})
                response=connection.getresponse()
                return response.status,response.read()
            finally:
                connection.close()

        assert fetch("/")==(200,b"served by HTTPRoute")
        assert fetch("/",host="other.example.test")[0] in (401,403,404)
        assert fetch("/",method="POST")[0] in (401,403,404)
        parent=json.loads(kubectl("get","httproute/traffic","-o","json"))["status"]["parents"][0]
        assert any(condition["type"]=="Accepted" and condition["status"]=="True" for condition in parent["conditions"])
        print("PASS live GatewayClass, Gateway, HTTPRoute and Service routing",flush=True)
        route["spec"]["rules"][0]["matches"][0]["path"]={"type":"Exact","value":"/exact"}
        apply(route)
        for _ in range(40):
            if fetch("/exact")== (200,b"exact HTTPRoute") and fetch("/")[0] in (401,403,404):
                break
            time.sleep(.2)
        else:
            raise AssertionError("HTTPRoute exact match did not converge")
        print("PASS host, HTTP method, exact path and hot reconciliation",flush=True)
        route["spec"]["rules"][0]["backendRefs"][0]["name"]="missing"
        apply(route)
        for _ in range(40):
            status=json.loads(kubectl("get","httproute/traffic","-o","json"))["status"]["parents"][0]
            if any(condition["type"]=="ResolvedRefs" and condition["status"]=="False" for condition in status["conditions"]) and fetch("/exact")[0] in (401,403,404):
                break
            time.sleep(.2)
        else:
            raise AssertionError("invalid backend condition not reported")
        assert fetch("/exact")[0] in (401,403,404)
        print("PASS invalid reference removed from traffic and reported in status",flush=True)
    nodes=kubectl("get","pods","-l",DATA_PLANE,"-o","wide")
    print(nodes)

if __name__=="__main__":
    main()
