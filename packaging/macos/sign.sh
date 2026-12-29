#!/bin/bash
# Keep keychain access compatible with the other Nexus programs.
identity=${NEXUS_SIGN_IDENTITY:--}
requirement=()
if [ "$identity" != - ]; then
    team=$(security find-certificate -c "$identity" -p | openssl x509 -noout -subject -nameopt multiline |
        sed -n 's/^ *organizationalUnitName *= *//p')
    if [ -z "$team" ]; then
        echo "the certificate $identity has no team" >&2
        exit 1
    fi
    # The three programs share the keys in the keychain, so to macOS they are all the same, in every version.
    requirement=("-r=designated => anchor apple generic and certificate leaf[subject.OU] = \"$team\"")
fi
sign() { codesign --force --sign "$identity" ${requirement[@]+"${requirement[@]}"} "$@"; }
