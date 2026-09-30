probe=$1 iface=$2 path=$3 joins=$4 secs=$5 igmp=$6 dir=$7
cd "$dir" || exit 1
now() { perl -MTime::HiRes=time -e 'printf "%.3f", time'; }
if [ "$igmp" = 1 ]; then
    tcpdump -i "$iface" -n -tt -l igmp >igmp.txt 2>igmp.err &
    tcpdump_pid=$!
    sleep 1
fi
: >times.txt
for i in $(seq -w 1 "$joins"); do
    start=$(now)
    LUNALUX_RX_PATH=$path "$probe" live tx.sdp --iface "$iface" --duration "$secs" \
        --interval 0.25 --json --no-audio >"join-$i.jsonl" 2>"join-$i.err"
    code=$?
    echo "$i $start $(now) exit=$code" >>times.txt
done
[ -n "${tcpdump_pid:-}" ] && kill "$tcpdump_pid" 2>/dev/null
sleep 0.5
rm -f remote.sh
tar -cf - .
cd / && rm -rf "$dir"
