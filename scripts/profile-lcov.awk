function is_project(path) {
    return index(path, root "/crates/") == 1 ||
           index(path, "crates/") == 1 ||
           index(path, "./crates/") == 1
}

function reset(    name) {
    file = ""
    for (name in fn_line) delete fn_line[name]
    for (name in fn_count) delete fn_count[name]
    for (name in fn_order) delete fn_order[name]
    fn_n = 0
    da_sum = 0
    da_hit = 0
    da_total = 0
}

BEGIN {
    sub(/\/+$/, "", root)
    out_functions = outdir "/functions.tsv"
    out_lines = outdir "/lines.tsv"
    out_files = outdir "/files.tsv"
    printf "" > out_functions
    printf "" > out_lines
    printf "" > out_files
    reset()
}

/^SF:/ {
    file = substr($0, 4)
    next
}

/^FN:/ {
    rest = substr($0, 4)
    comma = index(rest, ",")
    if (comma > 0) {
        line = substr(rest, 1, comma - 1)
        name = substr(rest, comma + 1)
        if (!(name in fn_line)) {
            fn_line[name] = line
            fn_order[++fn_n] = name
        }
    }
    next
}

/^FNDA:/ {
    rest = substr($0, 6)
    comma = index(rest, ",")
    if (comma > 0) {
        count = substr(rest, 1, comma - 1) + 0
        name = substr(rest, comma + 1)
        fn_count[name] = count
        if (!(name in fn_line)) {
            fn_line[name] = 0
            fn_order[++fn_n] = name
        }
    }
    next
}

/^DA:/ {
    rest = substr($0, 4)
    comma = index(rest, ",")
    if (comma > 0) {
        line = substr(rest, 1, comma - 1)
        count = substr(rest, comma + 1) + 0
        da_sum += count
        da_total++
        if (count > 0) da_hit++
        if (is_project(file)) {
            print file "\t" line "\t" count > out_lines
        }
    }
    next
}

/^end_of_record$/ {
    if (is_project(file)) {
        for (i = 1; i <= fn_n; i++) {
            name = fn_order[i]
            print file "\t" fn_line[name] "\t" fn_count[name] "\t" name > out_functions
        }
        print da_sum "\t" da_hit "\t" da_total "\t" file > out_files
    }
    reset()
    next
}
