;; Generated from DeepSeek (deepseek/deepseek-v4.1-flash) Synara Mod: Secret Sentinel
(module
  (memory (export "memory") 1)
  (data (i32.const 1024) "[{\22modId\22:\22secret-sentinel\22,\22modName\22:\22Secret Sentinel\22,\22slot\22:\22composer.band\22,\22root\22:{\22kind\22:\22row\22,\22gap\22:8.0,\22children\22:[{\22kind\22:\22badge\22,\22label\22:\22SECRETS GUARD\22,\22tone\22:\22accent\22},{\22kind\22:\22text\22,\22value\22:\224 rules armed \5cu00b7 3 blocked today\22,\22tone\22:\22mono\22},{\22kind\22:\22spacer\22},{\22kind\22:\22badge\22,\22label\22:\22ARMED\22,\22tone\22:\22ok\22}]}},{\22modId\22:\22secret-sentinel\22,\22modName\22:\22Secret Sentinel\22,\22slot\22:\22dock.pane\22,\22root\22:{\22kind\22:\22col\22,\22gap\22:8.0,\22children\22:[{\22kind\22:\22text\22,\22value\22:\22Secret Sentinel\22,\22tone\22:\22strong\22},{\22kind\22:\22text\22,\22value\22:\22128 tool calls scanned \5cu00b7 3 blocked \5cu00b7 1 pending confirm\22,\22tone\22:\22muted\22},{\22kind\22:\22progress\22,\22ratio\22:0.92},{\22kind\22:\22sparkline\22,\22values\22:[0.1,0.2,0.15,0.4,0.35,0.6,0.5,0.8,0.7,0.92]},{\22kind\22:\22code\22,\22value\22:\22AKIA\5cu2026EXAMPLE \5cu2192 blocked (aws-access-key)\22},{\22kind\22:\22row\22,\22gap\22:8.0,\22children\22:[{\22kind\22:\22button\22,\22label\22:\22Run /secretscan\22,\22action_id\22:\22secretscan.run\22,\22tone\22:\22accent\22},{\22kind\22:\22button\22,\22label\22:\22Redact hits\22,\22action_id\22:\22redact.run\22,\22tone\22:\22warn\22}]}]}}]")
  (func (export "synara_alloc") (param $len i32) (result i32)
    (i32.const 8192))
  (func (export "synara_evaluate_ui") (param $ptr i32) (param $len i32) (result i64)
    (i64.or
      (i64.shl (i64.const 1024) (i64.const 32))
      (i64.const 996)))
)
