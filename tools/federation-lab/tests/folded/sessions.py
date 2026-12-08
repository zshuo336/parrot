# SPDX-License-Identifier: AGPL-3.0-only
import json, re, subprocess, sys
project, compose_file = sys.argv[1:]
compose = ['docker','compose','-p',project,'-f',compose_file]
sockets = {}
inspect = r"""
for proc in /proc/[0-9]*; do
  [[ $(cat "$proc/comm" 2>/dev/null) == parrot-node ]] || continue
  node=$(tr '\0' '\n' <"$proc/environ" | sed -n 's/^PARROT_NODE_ID=//p')
  for fd in "$proc"/fd/*; do
    link=$(readlink "$fd") || continue
    if [[ $link =~ ^socket:\[([0-9]+)\]$ ]]; then
      awk -v id="$node" -v inode="${BASH_REMATCH[1]}" '$4=="01" && $10==inode {print id, $2, $3}' "$proc/net/tcp" "$proc/net/tcp6"
    fi
  done
done
"""
for cid in subprocess.check_output(compose+['ps','-q'],text=True).split():
    for row in subprocess.check_output(['docker','exec',cid,'bash','-c',inspect],text=True).splitlines():
        node,source,target=row.split()
        assert re.fullmatch('fold-c[01]-n[0-2]',node)
        sockets[(source,target)] = node
pairs=set()
for (a,b),node in sockets.items():
    if (b,a) in sockets and sockets[(b,a)]!=node:
        pairs.add(tuple(sorted((node,sockets[(b,a)]))))
required={('fold-c0-n0','fold-c1-n0')}
required.update((f'fold-c{c}-n0',f'fold-c{c}-n{i}') for c in range(2) for i in (1,2))
print('established_node_pairs='+json.dumps(sorted(pairs)),flush=True)
assert required<=pairs,required-pairs
