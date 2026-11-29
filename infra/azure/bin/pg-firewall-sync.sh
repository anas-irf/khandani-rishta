#!/usr/bin/env bash
# Keeps this VM's PostgreSQL firewall rule pointed at the VM's current outbound address.
# Runs every minute from pg-firewall-sync.timer, with settings from pg-firewall-sync.service.
#
# The VM has no public IP of its own (a Standard IP costs about $3.65 a month). Its traffic
# leaves through Azure's default outbound access, whose address belongs to Microsoft and can
# change, mostly when the VM is deallocated or moved to another host. When the address no
# longer matches the rule, this updates the rule through Azure Resource Manager, signed in as
# the VM's managed identity. That identity has a custom role that can only read and write
# firewall rules on the server (infra/azure/README.md, section 3).
#
# Only curl and sed: there is no jq or Azure CLI on the VM.
set -euo pipefail

: "${PG_SERVER:?PG_SERVER must be set}"
: "${PG_FIREWALL_RULE:?PG_FIREWALL_RULE must be set}"

imds=http://169.254.169.254/metadata
api_version=2024-08-01

imds_get() {
  curl -fsS --max-time 5 -H Metadata:true "${imds}/$1"
}

# Prints one string field of a single-line JSON document.
json_field() {
  sed -n "s/.*\"$1\" *: *\"\([^\"]*\)\".*/\1/p"
}

ip="$(curl -fsS --max-time 10 https://1.1.1.1/cdn-cgi/trace | sed -n 's/^ip=//p')"
if [[ ! "${ip}" =~ ^[0-9]{1,3}(\.[0-9]{1,3}){3}$ ]]; then
  echo "Could not read this VM's outbound IPv4 address (got '${ip}')" >&2
  exit 1
fi

subscription="$(imds_get 'instance/compute/subscriptionId?api-version=2021-02-01&format=text')"
group="$(imds_get 'instance/compute/resourceGroupName?api-version=2021-02-01&format=text')"
token="$(imds_get 'identity/oauth2/token?api-version=2018-02-01&resource=https://management.azure.com/' |
  json_field access_token)"
if [[ -z "${token}" ]]; then
  echo "Could not get a token for the VM's managed identity" >&2
  exit 1
fi

url="https://management.azure.com/subscriptions/${subscription}/resourceGroups/${group}"
url+="/providers/Microsoft.DBforPostgreSQL/flexibleServers/${PG_SERVER}"
url+="/firewallRules/${PG_FIREWALL_RULE}?api-version=${api_version}"

# The token goes to curl on stdin (-K -), so it never appears in the process list.
arm() {
  local method="$1"
  shift
  printf 'header = "Authorization: Bearer %s"\n' "${token}" |
    curl --config - -fsS --max-time 30 -X "${method}" \
      -H "Content-Type: application/json" "$@" "${url}"
}

# Empty when the rule doesn't exist yet; the PUT below creates it.
allowed() {
  arm GET 2>/dev/null | json_field startIpAddress || true
}

current="$(allowed)"
if [[ "${current}" == "${ip}" ]]; then
  exit 0
fi

echo "Outbound address is ${ip} but rule ${PG_FIREWALL_RULE} allows '${current:-nothing}'. Updating it"
arm PUT --data "{\"properties\":{\"startIpAddress\":\"${ip}\",\"endIpAddress\":\"${ip}\"}}" >/dev/null

# Wait until the change shows, so the next run doesn't send it again.
for _ in $(seq 1 30); do
  sleep 10
  if [[ "$(allowed)" == "${ip}" ]]; then
    echo "Rule ${PG_FIREWALL_RULE} now allows ${ip}"
    exit 0
  fi
done

echo "Rule ${PG_FIREWALL_RULE} still doesn't show ${ip} after 5 minutes" >&2
exit 1
