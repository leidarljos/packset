# Security Policy

packset is a local memory pack. One daemon owns one LMDB file. Clients on the same host talk to it over loopback HTTP and Cap'n Proto. A separate stdio process serves the read-only MCP surface, and the dense encoder runs as its own child.

## Supported versions

| Version | Supported |
| --- | --- |
| 0.20.x | Yes |
| 0.19.x | Yes |
| main | Yes |
| older | No |

## Trust boundaries

- The HTTP and Cap'n Proto memory daemon binds to 127.0.0.1. It is a local writer for the host that started it, not a service for other machines.
- Atoms are untrusted text. LMDB and milli store the bytes a client wrote. The pack does not treat that text as instructions to itself.
- The MCP server speaks over stdio and is read-only. The embedding encoder is a separate child process, so a fault in the encoder stays outside the writer.
- Credential-shaped text is stored as an atom and labeled. The pack is not a secret store. A live token written into a claim is data, not a hidden credential.

## Reporting a vulnerability

Do not open a public GitHub issue.

Report privately to [rgoswami@ieee.org](mailto:rgoswami@ieee.org). Include the affected version or commit SHA, a reproducer, and the impact.
