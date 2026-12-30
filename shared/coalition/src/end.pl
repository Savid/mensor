# Kills everything in this program's own coalition but itself: see END in
# lib.rs. Perl is what macOS has that can ask the kernel. The calls are those
# sys.rs makes, by their numbers in XNU's bsd/sys/proc_info_private.h, all of
# system call 336, proc_info: 1 lists pids, 2 tells of one, 17 signals one and
# its version. A pid whose process has changed is thus never hit, and an
# answer of another size is none.
use strict;

sub told {
    my ($pid, $flavor, $size) = @_;
    my $answer = "\0" x $size;
    return syscall(336, 2, $pid, $flavor, 0, $answer, $size) == $size ? $answer : undef;
}

my $own = unpack 'Q', told($$, 20, 40) // exit 1;
exit 1 unless $own;
my $until = time + 10;
for (my $empty = 0; $empty < 2 && time < $until;) {
    my $pids = "\0" x (4 * 65536);
    my $got = syscall(336, 1, 1, 0, 0, $pids, length $pids);
    exit 1 if $got <= 0;
    $empty++;
    for my $pid (unpack 'l*', substr $pids, 0, $got) {
        next if $pid <= 0 || $pid == $$;
        # The version first, so that the rest is of that process or later.
        my $version = told($pid, 17, 56) // next;
        next if $own != unpack 'Q', told($pid, 20, 40) // next;
        my $token = pack 'L8', (0) x 5, $pid, 0, unpack 'x32 L', $version;
        # One that refuses, such as root's, always will.
        $empty = 0 if syscall(336, 17, 0, 9, 0, $token, 32) == 0;
    }
    select undef, undef, undef, 0.001;
}
