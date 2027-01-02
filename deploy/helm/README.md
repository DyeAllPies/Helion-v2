# Helion Helm chart — design scaffolding, not a deployment artefact

This chart describes what a Kubernetes deployment of Helion **would**
look like:

- `coordinator-deployment.yaml` — single-replica `Deployment`
- `node-daemonset.yaml` — one `DaemonSet` pod per cluster node
- `coordinator-service.yaml` / `coordinator-ingress.yaml` — REST
  entry point
- `configmap.yaml` — coordinator configuration
- `coordinator-pvc.yaml` — persistence volume for the redb state
- `coordinator-networkpolicy.yaml` — egress/ingress pinning
- `coordinator-serviceaccount.yaml` / `node-serviceaccount.yaml` —
  workload identity
- `values-eks.yaml` / `values-gke.yaml` / `values-do.yaml` —
  per-cloud parameter overlays

## Status

**The chart has never been installed against a real Kubernetes
cluster.** Helion runs under Docker Compose locally and under
GitHub Actions CI. `.github/workflows/cd.yml` deploys the chart on
a `v*` tag; those steps have not been run against a cluster, and no
CI job lints or dry-runs the chart. The manifests are kept as a
reference for what production would look like, not as a supported
install path.

Treat them as:

- A worked example of the `Deployment` + `DaemonSet` split the
  architecture doc describes.
- A target shape for a future project that wants to pick up
  Helion and actually deploy it.

If you are the future reader taking Helion to production: expect
to exercise every manifest under a real cluster, reconcile it
against today's Kubernetes APIs, and wire a CI job that runs
`helm lint` + a dry-run install on every change before trusting
any of these to drive real infrastructure.

## Install

These commands have not been run. They are written for the Rust
coordinator and node images and assume a release named `helion`.

You create two Secrets; the chart holds no secret value. Their default
names are `<fullname>-secrets` and `<fullname>-ca`, where `<fullname>`
follows the release name (`helion` here). `auth.existingSecret` and
`node.caSecret.name` override them.

```bash
kubectl create secret generic helion-secrets \
  --from-literal=join-token="$(openssl rand -hex 32)" \
  --from-literal=secretstore-kek="$(openssl rand -hex 32)"
helm install helion ./deploy/helm
kubectl rollout status deploy/helion-coordinator
kubectl exec deploy/helion-coordinator -- cat /app/state/ca.pem > ca.pem
kubectl create secret generic helion-ca --from-file=ca.pem
```

Do not pass `--wait` or `--atomic` on the first install: node pods wait
for the CA Secret, which can only be made once the coordinator is up.
For a cloud cluster, add the matching overlay to `helm install`, for
example `-f deploy/helm/values-eks.yaml`.

### kind

Before `helm install`, build the two images and load them into the
cluster:

```bash
docker build -f Dockerfile.coordinator-rust -t helion-coordinator:latest .
docker build -f Dockerfile.node-full-rust -t helion-node:latest .
kind load docker-image helion-coordinator:latest helion-node:latest
```

### Deploying with cd.yml

The workflow creates `helion-secrets` and `helion-ca` in the `helion`
namespace when they are absent, and never rewrites either.

- Keep a copy of `helion-secrets`. If it is lost while the state volume
  remains, restore it before deploying: a new key cannot open what the
  old one sealed.
- The workflow stops when `helion-ca` exists without `helion-secrets`.
- If the state volume is deleted, delete `helion-ca` too, or the nodes
  trust the old CA. Once the next deploy has created the new `helion-ca`,
  run `kubectl rollout restart ds/helion-node -n helion`: redeploying the
  same tag does not restart the node pods.

### A test job

Forward the port in a second shell (the command blocks):

```bash
kubectl port-forward svc/helion-coordinator 8080:8080
```

Then submit a job and read it back:

```bash
TOKEN="$(kubectl exec deploy/helion-coordinator -- cat /app/state/root-token)"
curl -k -H "Authorization: Bearer $TOKEN" -H "Content-Type: application/json" \
  -d '{"id":"hello","command":"/bin/echo","args":["hi"]}' \
  https://localhost:8080/jobs
curl -k -H "Authorization: Bearer $TOKEN" https://localhost:8080/jobs/hello
```

### Operating notes

- Every replaced node pod enrols under a new id. The old id stays listed
  until `POST /admin/nodes/{id}/forget`.
- After replacing the CA Secret, run
  `kubectl rollout restart ds/helion-node`.
- With the default local artifact backend, coordinator and nodes do not
  share artifacts.

See the project [`docs/architecture/`](../../docs/architecture/)
for the architectural shape the chart is modelling.
