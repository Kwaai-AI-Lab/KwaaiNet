import json,sys
rows=json.load(open(sys.argv[1])); snap=sys.argv[2]
r=[x for x in rows if x['snapshot']==snap][0]
print(f"{snap}: consolidated {r['consolidated']}/{r['n_chunks']}, STM {r['stm_bytes']/1e6:.2f} MB, graph {r['graph_bytes']/1e6:.2f} MB, codec {r['codec_bytes']/1e3:.0f} kB")
pts={p['arm']:p for p in r['points']}
for pol in ['consolidated','residual','random']:
  print(pol)
  for f in ['strict','0.1','0.25','0.5','0.75','0.9']:
    k=f"F-binary|{pol}|{f}"
    if k not in pts: continue
    line=f"  {f:>6} memSTM {pts[k]['memory_stm_ratio']:.3f} | binary {pts[k]['recall_drop']:+.3f}"
    for arm in ['F-graded','F-angular']:
      for b in [32,96,384]:
        q=[p for p in r['points'] if p['arm']==f"{arm}|{pol}|{f}" and p['bits']==b][0]
        line+=f" | {arm[2:5]}{b} {q['recall_drop']:+.3f}"
    print(line)
