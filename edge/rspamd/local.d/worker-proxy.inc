# Rspamd talks to Postfix as a milter and scans messages itself.
milter = yes;
timeout = 120s;
upstream "local" {
  default = yes;
  self_scan = yes;
}
# Any local user can reach the proxy, so it never reads a file or shared
# memory a client names.
allow_file_and_shm_inputs = false;
