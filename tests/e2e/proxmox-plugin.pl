#!/usr/bin/perl
# Calls the storage plugin of Proxmox VE the way its web interface does.
# proxmox-plugin.pl COMMAND [VOLUME] [VALUE], settings come from the environment.
use strict;
use warnings;
use JSON;
use PVE::Storage::PBSPlugin;

my $id = 'dyskova';
my $class = 'PVE::Storage::PBSPlugin';
my $scfg = {
    type => 'pbs', server => '127.0.0.1', port => $ENV{PBS_PORT}, datastore => $ENV{PBS_STORE},
    username => $ENV{PBS_LOGIN}, fingerprint => $ENV{PBS_FINGERPRINT}, content => { backup => 1 },
};
my ($command, $volume, $value) = @ARGV;
my $json = JSON->new->canonical->allow_nonref;

if ($command eq 'activate') {
    print $class->activate_storage($id, $scfg, {}), "\n";
} elsif ($command eq 'status') {
    print $json->encode([$class->status($id, $scfg, {})]), "\n";
} elsif ($command eq 'list') {
    print $json->encode($class->list_volumes($id, $scfg, undef, ['backup'])), "\n";
} elsif ($command eq 'size') {
    $volume =~ s/^\Q$id\E://;
    print scalar($class->volume_size_info($scfg, $id, $volume)), "\n";
} elsif ($command eq 'set-notes' || $command eq 'set-protected') {
    $volume =~ s/^\Q$id\E://;
    $class->update_volume_attribute($scfg, $id, $volume, substr($command, 4), $value);
} elsif ($command eq 'get-notes' || $command eq 'get-protected') {
    $volume =~ s/^\Q$id\E://;
    print $class->get_volume_attribute($scfg, $id, $volume, substr($command, 4)), "\n";
} elsif ($command eq 'config') {
    $volume =~ s/^\Q$id\E://;
    print $class->extract_vzdump_config($scfg, $volume, $id);
} elsif ($command eq 'free') {
    $volume =~ s/^\Q$id\E://;
    $class->free_image($id, $scfg, $volume);
} elsif ($command eq 'prune') {
    my $list = $class->prune_backups($scfg, $id, { 'keep-last' => $value }, $volume, 'qemu', 0, sub { });
    print $json->encode($list), "\n";
} else {
    die "unknown command $command\n";
}
