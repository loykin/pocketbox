module github.com/loykin/pocketbox

go 1.25.0

require (
	github.com/ebitengine/purego v0.11.3
	loykin.github.io/pocketbox/native v0.0.1
)

// In this repository it is the library that scripts/core.sh built. Nobody else who uses this module
// gets this line, but the release, see docs/sdk-distribution.md.
replace loykin.github.io/pocketbox/native => ./target/dist/go
