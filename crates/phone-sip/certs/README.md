# Pinned CA chain for VoIP.ms SIP/TLS

`voipms-ca.pem` is the trust anchor written into the private baresip profile as `sip_cafile`
(instead of the system bundle). baresip 1.1.0 does **not** check the server name against the
certificate, so without a pin any publicly trusted certificate would be accepted for any host.

## Origin

Fetched anonymously (no account) on **2026-12-17** from the public TLS endpoints of three POPs:

```sh
for p in montreal1 toronto1 newyork1; do
  openssl s_client -connect $p.voip.ms:5061 -servername $p.voip.ms -showcerts </dev/null
done
```

All three present the same leaf (`CN=amsterdam1.voip.ms`, a SAN certificate listing every POP,
issued by Let's Encrypt `YR2`) and the chain `leaf -> YR2 -> Root YR`. The leaf is **not** pinned
(it rotates every ~60 days). The file holds the three CA certificates needed to build a chain
to a self-signed anchor, in this order:

| # | Subject | Issuer | Valid until | SHA-256 fingerprint |
|---|---|---|---|---|
| 1 | `C=US, O=Let's Encrypt, CN=YR2` | Root YR | 2028-09-02 | `23:8B:85:A0:09:9C:65:B9:70:47:7D:57:24:F1:A1:D4:75:CE:50:58:CF:FE:4E:FA:87:33:89:9B:DB:86:3C:47` |
| 2 | `C=US, O=ISRG, CN=Root YR` (cross-signed) | ISRG Root X1 | 2032-09-02 | `07:26:39:D0:B1:40:D5:BF:FA:E1:6A:D9:C3:F6:CC:60:86:04:06:21:F5:1E:E6:1A:6D:46:A8:91:5C:07:CF:76` |
| 3 | `C=US, O=Internet Security Research Group, CN=ISRG Root X1` (self-signed) | itself | 2035-06-04 | `96:BC:EC:06:26:49:76:F3:74:60:77:9A:CF:28:C5:A7:CF:E8:A3:C0:AA:E1:1A:8F:FC:EE:05:C0:BD:DF:08:C6` |

Certificate 3 came from the system store (`/etc/ssl/certs/ISRG_Root_X1.pem`); 1 and 2 from the
server chain. Verified with
`openssl verify -CAfile voipms-ca.pem -untrusted voipms-ca.pem <leaf>` for the leaves of all
three POPs (OK).

Honest scope of the pin: it limits trust to the ISRG/Let's Encrypt hierarchy rather than the
~140 roots of the system store. It does not bind to VoIP.ms itself, because baresip performs no
hostname check and Let's Encrypt issues for any domain.

## Updating

Re-run the command above, split the chain (`awk '/BEGIN/{n++} {print > "c" n ".pem"}'`),
compare fingerprints (`openssl x509 -noout -fingerprint -sha256 -in cN.pem`), and replace the
file. Update the table and the date here. If VoIP.ms moves to another CA, replace the whole chain.

## Rotation fails closed

`sip_verify_server yes` is always set. If VoIP.ms re-issues through a CA that is not in this
file (for example a new Let's Encrypt generation), registration fails with a TLS error
(`CALL_CLOSED "Protocol error"` / `REGISTER_FAIL`) and nothing falls back to the system store or
to unverified TLS. The setup card must then say **"server certificate changed"** and point to an
app update. Advanced users can set `ProfileConfig::ca_file` to their own bundle.
