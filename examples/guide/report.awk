$1 == "ERROR" { errors++ }
END {
    printf "lines=%d errors=%d\n", NR, errors
    if (errors) exit 1
}
