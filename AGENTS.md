# Working in Syzygy

Read [ONTOLOGY.md](ONTOLOGY.md) before planning edits or reviewing architecture. For each behavior identify the owner, existing implementation, affected callers and permitted dependencies. Make the change at its owner. Migrate consumers and retire superseded paths in the same change.

Preserve the existing boundaries during routine work. When a request explicitly changes ownership, update the ontology with the code and explain the transfer and its impact on consumers. Review against the pre-edit ontology and the request. Never relax the rules just to accommodate an implementation.

Use the verification instructions in [README.md](README.md). Check external consumers such as FCA and independently usable provider crates before changing public contracts.
