# Rspamd talks to Postfix as a milter and scans messages itself.
milter = yes;
timeout = 120s;
upstream "local" {
  default = yes;
  self_scan = yes;
}
