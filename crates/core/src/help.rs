//! 上游 mdadm 4.3 的帮助文本（ReadMe.c 的 `Help`/`Help_*`/`OptionHelp`）。
//!
//! 这些常量是从 VM 上的参考二进制 `/sbin/mdadm.probe` 实测输出一字不差转写来的，
//! 对应 mdadm.c:1196-1206 的 `mode_help[mode]` 派发与 mdadm.c:282-290 的
//! `-c --help` 特例，改动前请先复跑 .state/g55help.sh 取真值。

/// 模式未定时 `--help` 打的是 ReadMe.c:225 的 `Help`，`--auto-detect` 因为
/// mode_help[AUTODETECT] == NULL 也回落到它（mdadm.c:1200-1202）。
pub const HELP_GENERAL: &str = r##"mdadm is used for building, managing, and monitoring
Linux md devices (aka RAID arrays)
Usage: mdadm --create device options...
            Create a new array from unused devices.
       mdadm --assemble device options...
            Assemble a previously created array.
       mdadm --build device options...
            Create or assemble an array without metadata.
       mdadm --manage device options...
            make changes to an existing array.
       mdadm --misc options... devices
            report on or modify various md related devices.
       mdadm --grow options device
            resize/reshape an active array
       mdadm --incremental device
            add/remove a device to/from an array as appropriate
       mdadm --monitor options...
            Monitor one or more array for significant changes.
       mdadm device options...
            Shorthand for --manage.
Any parameter that does not start with '-' is treated as a device name
or, for --examine-bitmap, a file name.
The first such name is often the name of an md device.  Subsequent
names are often names of component devices.

 For detailed help on the above major modes use --help after the mode
 e.g.
         mdadm --assemble --help
 For general help on options use
         mdadm --help-options
"##;

/// --assemble -h（mode_help[ASSEMBLE]）。
pub const HELP_ASSEMBLE: &str = r##"Usage: mdadm --assemble device options...
       mdadm --assemble --scan options...

This usage assembles one or more raid arrays from pre-existing
components.
For each array, mdadm needs to know the md device, the identity of
the array, and a number of sub devices. These can be found in a number
of ways.

The md device is given on the command line, is found listed in the
config file, or can be deduced from the array identity.
The array identity is determined either from the --uuid, --name, or
--super-minor commandline arguments, from the config file,
or from the first component device on the command line.

The different combinations of these are as follows:
 If the --scan option is not given, then only devices and identities
 listed on the command line are considered.
 The first device will be the array device, and the remainder will be
 examined when looking for components.
 If an explicit identity is given with --uuid or --super-minor, then
 only devices with a superblock which matches that identity is considered,
 otherwise every device listed is considered.

 If the --scan option is given, and no devices are listed, then
 every array listed in the config file is considered for assembly.
 The identity of candidate devices are determined from the config file.
 After these arrays are assembled, mdadm will look for other devices
 that could form further arrays and tries to assemble them.  This can
 be disabled using the 'AUTO' option in the config file.

 If the --scan option is given as well as one or more devices, then
 Those devices are md devices that are to be assembled.  Their identity
 and components are determined from the config file.

 If mdadm can not find all of the components for an array, it will assemble
 it but not activate it unless --run or --scan is given.  To preserve this
 behaviour even with --scan, add --no-degraded.  Note that "all of the
 components" means as many as were present the last time the array was running
 as recorded in the superblock.  If the array was already degraded, and
 the missing device is not a new problem, it will still be assembled.  It
 is only newly missing devices that cause the array not to be started.

Options that are valid with --assemble (-A) are:
  --bitmap=          : bitmap file to use with the array
  --uuid=       -u   : uuid of array to assemble. Devices which don't
                       have this uuid are excluded
  --super-minor= -m  : minor number to look for in super-block when
                       choosing devices to use.
  --name=       -N   : Array name to look for in super-block.
  --config=     -c   : config file
  --scan        -s   : scan config file for missing information
  --run         -R   : Try to start the array even if not enough devices
                       for a full array are present
  --force       -f   : Assemble the array even if some superblocks appear
                     : out-of-date.  This involves modifying the superblocks.
  --update=     -U   : Update superblock: try '-A --update=?' for option list.
  --no-degraded      : Assemble but do not start degraded arrays.
  --readonly    -o   : Mark the array as read-only. No resync will start.
"##;

/// --build -h（mode_help[BUILD]）。
pub const HELP_BUILD: &str = r##"Usage:  mdadm --build device -chunk=X --level=Y --raid-devices=Z devices

 This usage is similar to --create.  The difference is that it creates
 a legacy array without a superblock.  With these arrays there is no
 different between initially creating the array and subsequently
 assembling the array, except that hopefully there is useful data
 there in the second case.

 The level may only be 0, 1, 10, linear, multipath, or faulty.
 All devices must be listed and the array will be started once complete.
 Options that are valid with --build (-B) are:
  --bitmap=          : file to store/find bitmap information in.
  --chunk=      -c   : chunk size of kibibytes
  --rounding=        : rounding factor for linear array (==chunk size)
  --level=      -l   : 0, 1, 10, linear, multipath, faulty
  --raid-devices= -n : number of active devices in array
  --bitmap-chunk=    : bitmap chunksize in Kilobytes.
  --delay=      -d   : bitmap update delay in seconds.
"##;

/// --create -h（mode_help[CREATE]）。
pub const HELP_CREATE: &str = r##"Usage:  mdadm --create device --chunk=X --level=Y --raid-devices=Z devices

 This usage will initialise a new md array, associate some
 devices with it, and activate the array.   In order to create an
 array with some devices missing, use the special word 'missing' in
 place of the relevant device name.

 Before devices are added, they are checked to see if they already contain
 raid superblocks or filesystems.  They are also checked to see if
 the variance in device size exceeds 1%.
 If any discrepancy is found, the user will be prompted for confirmation
 before the array is created.  The presence of a '--run' can override this
 caution.

 If the --size option is given then only that many kilobytes of each
 device is used, no matter how big each device is.
 If no --size is given, the apparent size of the smallest drive given
 is used for raid level 1 and greater, and the full device is used for
 other levels.

 Options that are valid with --create (-C) are:
  --bitmap=          -b : Create a bitmap for the array with the given filename
                        : or an internal bitmap if 'internal' is given
  --chunk=           -c : chunk size in kibibytes
  --rounding=           : rounding factor for linear array (==chunk size)
  --level=           -l : raid level: 0,1,4,5,6,10,linear,multipath and synonyms
  --parity=          -p : raid5/6 parity algorithm: {left,right}-{,a}symmetric
  --layout=             : same as --parity, for RAID10: [fno]NN 
  --raid-devices=    -n : number of active devices in array
  --spare-devices=   -x : number of spare (eXtra) devices in initial array
  --size=            -z : Size (in K) of each drive in RAID1/4/5/6/10 - optional
  --data-offset=        : Space to leave between start of device and start
                        : of array data.
  --force            -f : Honour devices as listed on command line.  Don't
                        : insert a missing drive for RAID5.
  --run              -R : insist of running the array even if not all
                        : devices are present or some look odd.
  --readonly         -o : start the array readonly - not supported yet.
  --name=            -N : Textual name for array - max 32 characters
  --bitmap-chunk=       : bitmap chunksize in Kilobytes.
  --delay=           -d : bitmap update delay in seconds.
  --write-journal=      : Specify journal device for RAID-4/5/6 array
  --consistency-policy= : Specify the policy that determines how the array
                     -k : maintains consistency in case of unexpected shutdown.
  --write-zeroes        : Write zeroes to the disks before creating. This will bypass initial sync.

"##;

/// --manage -h，以及 `-f`/`--add` 那批模式无关动作把模式定成 MANAGE 后的 -h。
pub const HELP_MANAGE: &str = r##"Usage: mdadm [mode] arraydevice [options] <component devices...>

This usage is for managing the component devices within an array.
The --manage option is not needed and is assumed if the first argument
is a device name or a management option.
The first device listed will be taken to be an md array device, any
subsequent devices are (potential) components of that array.

Options that are valid with management mode are:
  --add         -a   : hotadd subsequent devices to the array
  --re-add           : subsequent devices are re-added if there were
                     : recent members of the array
  --remove      -r   : remove subsequent devices, which must not be active
  --fail        -f   : mark subsequent devices a faulty
  --set-faulty       : same as --fail
  --replace          : mark device(s) to be replaced by spares.  Once
                     : replacement completes, device will be marked faulty
  --with             : Indicate which spare a previous '--replace' should
                     : prefer to use
  --run         -R   : start a partially built array
  --stop        -S   : deactivate array, releasing all resources
  --readonly    -o   : mark array as readonly
  --readwrite   -w   : mark array as readwrite
"##;

/// -D/-E/-Q/-S/-R/--zero-superblock 等 misc 家族 -h（mode_help[MISC]）。
pub const HELP_MISC: &str = r##"Usage: mdadm misc_option  devices...

This usage is for performing some task on one or more devices, which
may be arrays or components, depending on the task.
The --misc option is not needed (though it is allowed) and is assumed
if the first argument in a misc option.

Options that are valid with the miscellaneous mode are:
  --query       -Q   : Display general information about how a
                       device relates to the md driver
  --detail      -D   : Display details of an array
  --detail-platform  : Display hardware/firmware details
  --examine     -E   : Examine superblock on an array component
  --examine-bitmap -X: Display contents of a bitmap file
  --examine-badblocks: Display list of known bad blocks on device
  --zero-superblock  : erase the MD superblock from a device.
  --run         -R   : start a partially built array
  --stop        -S   : deactivate array, releasing all resources
  --readonly    -o   : mark array as readonly
  --readwrite   -w   : mark array as readwrite
  --test        -t   : exit status 0 if ok, 1 if degrade, 2 if dead, 4 if missing
  --wait        -W   : wait for resync/rebuild/recovery to finish
  --action=          : initiate or abort ('idle' or 'frozen') a 'check' or 'repair'.
"##;

/// --monitor -h（mode_help[MONITOR]）。
pub const HELP_MONITOR: &str = r##"Usage: mdadm --monitor options devices

This usage causes mdadm to monitor a number of md arrays by periodically
polling their status and acting on any changes.
If any devices are listed then those devices are monitored, otherwise
all devices listed in the config file are monitored.
The address for mailing advisories to, and the program to handle
each change can be specified in the config file or on the command line.
There must be at least one destination for advisories, whether
an email address, a program, or --syslog

Options that are valid with the monitor (-F --follow) mode are:
  --mail=       -m   : Address to mail alerts of failure to
  --program=    -p   : Program to run when an event is detected
  --alert=           : same as --program
  --syslog      -y   : Report alerts via syslog
  --increment=  -r   : Report RebuildNN events in the given increment. default=20
  --delay=      -d   : seconds of delay between polling state. default=60
  --config=     -c   : specify a different config file
  --scan        -s   : find mail-address/program in config file
  --daemonise   -f   : Fork and continue in child, parent exits
  --pid-file=   -i   : In daemon mode write pid to specified file instead of stdout
  --oneshot     -1   : Check for degraded arrays, then exit
  --test        -t   : Generate a TestMessage event against each array at startup
"##;

/// --grow -h（mode_help[GROW]）。
pub const HELP_GROW: &str = r##"Usage: mdadm --grow device options

This usage causes mdadm to attempt to reconfigure a running array.
This is only possibly if the kernel being used supports a particular
reconfiguration.

Options that are valid with the grow (-G --grow) mode are:
  --level=           -l : Tell mdadm what level to convert the array to.
  --layout=          -p : For a FAULTY array, set/change the error mode.
                        : for other arrays, update the layout
  --size=            -z : Change the active size of devices in an array.
                        : This is useful if all devices have been replaced
                        : with larger devices.   Value is in Kilobytes, or
                        : the special word 'max' meaning 'as large as possible'.
  --assume-clean        : When increasing the --size, this flag will avoid
                        : a resync of the new space
  --chunk=           -c : Change the chunksize of the array
  --raid-devices=    -n : Change the number of active devices in an array.
  --add=             -a : Add listed devices as part of reshape.  This is
                        : needed for resizing a RAID0 which cannot have
                        : spares already present.
  --bitmap=          -b : Add or remove a write-intent bitmap.
  --backup-file= file   : A file on a different device to store data for a
                        : short time while increasing raid-devices on a
                        : RAID4/5/6 array. Also needed throughout a reshape
                        : when changing parameters other than raid-devices
  --array-size=      -Z : Change visible size of array. This does not change any
                        : data on the device, and is not stable across restarts.
  --data-offset=        : Location on device to move start of data to.
  --consistency-policy= : Change the consistency policy of an active array.
                     -k : Currently works only for PPL with RAID5.
"##;

/// --incremental -h（mode_help[INCREMENTAL]）。
pub const HELP_INCR: &str = r##"Usage: mdadm --incremental [-Rqrsf] device

This usage allows for incremental assembly of md arrays.  Devices can be
added one at a time as they are discovered.  Once an array has all expected
devices, it will be started.

Optionally, the process can be reversed by using the fail option.
When fail mode is invoked, mdadm will see if the device belongs to an array
and then both fail (if needed) and remove the device from that array.

Options that are valid with incremental assembly (-I --incremental) are:
  --run         -R : Run arrays as soon as a minimal number of devices are
                   : present rather than waiting for all expected.
  --quiet       -q : Don't print any information messages, just errors.
  --rebuild-map -r : Rebuild the 'map' file that mdadm uses for tracking
                   : partial arrays.
  --scan        -s : Use with -R to start any arrays that have the minimal
                   : required number of devices, but are not yet started.
  --fail        -f : First fail (if needed) and then remove device from
                   : any array that it is a member of.
"##;

/// mdadm.c:282-290 的 “special case of -c --help”（ReadMe.c:617 Help_config）。
pub const HELP_CONFIG: &str = r##" The config file contains, apart from blank lines and comment lines that
 start with a hash(#), array lines, device lines, and various
 configuration lines.
 Each line is constructed of a number of space separated words, and can
 be continued on subsequent physical lines by indenting those lines.

 A device line starts with the word 'device' and then has a number of words
 which identify devices.  These words should be names of devices in the
 filesystem, and can contain wildcards. There can be multiple words or each
 device line, and multiple device lines.  All devices so listed are checked
 for relevant super blocks when assembling arrays.

 An array line start with the word 'array'.  This is followed by the name of
 the array device in the filesystem, e.g. '/dev/md2'.  Subsequent words
 describe the identity of the array, used to recognise devices to include in the
 array.  The identity can be given as a UUID with a word starting 'uuid=', or
 as a minor-number stored in the superblock using 'super-minor=', or as a list
 of devices.  This is given as a comma separated list of names, possibly
 containing wildcards, preceded by 'devices='. If multiple critea are given,
 than a device must match all of them to be considered.

 Other configuration lines include:
  mailaddr, mailfrom, program, monitordelay    used for --monitor mode
  create, auto                                 used when creating device names in /dev
  homehost, homecluster, policy, part-policy   used to guide policy in various
                                               situations

For more details see mdadm.conf(5).

"##;

/// --help-options（ReadMe.c:258 OptionHelp）。
pub const OPTION_HELP: &str = r##"Any parameter that does not start with '-' is treated as a device name
or, for --examine-bitmap, a file name.
The first such name is often the name of an md device.  Subsequent
names are often names of component devices.

Some common options are:
  --help        -h   : General help message or, after above option,
                       mode specific help message
  --help-options     : This help message
  --version     -V   : Print version information for mdadm
  --verbose     -v   : Be more verbose about what is happening
  --quiet       -q   : Don't print un-necessary messages
  --brief       -b   : Be less verbose, more brief
  --export      -Y   : With --detail, --detail-platform or --examine use
                       key=value format for easy import into environment
  --force       -f   : Override normal checks and be more forceful

  --assemble    -A   : Assemble an array
  --build       -B   : Build an array without metadata
  --create      -C   : Create a new array
  --detail      -D   : Display details of an array
  --examine     -E   : Examine superblock on an array component
  --examine-bitmap -X: Display the detail of a bitmap file
  --examine-badblocks: Display list of known bad blocks on device
  --monitor     -F   : monitor (follow) some arrays
  --grow        -G   : resize/ reshape and array
  --incremental -I   : add/remove a single device to/from an array as appropriate
  --query       -Q   : Display general information about how a
                       device relates to the md driver
  --auto-detect      : Start arrays auto-detected by the kernel
"##;
/// ReadMe.c:649-659 的 `mode_help[]` 派发：`-h`/`--help` 在 getopt 循环走完后
/// （mdadm.c:1196-1206）按最终模式选文本，NULL（AUTODETECT）回落 `Help`。
/// 候选把上游 MISC 拆成了多个 Mode，所以这里按 upstream_mode_key 同款的分组归并。
pub fn mode_help(mode: Option<crate::cli::Mode>) -> &'static str {
    use crate::cli::Mode;
    match mode {
        None | Some(Mode::AutoDetect) => HELP_GENERAL,
        Some(Mode::Assemble) => HELP_ASSEMBLE,
        Some(Mode::Build) => HELP_BUILD,
        Some(Mode::Create) => HELP_CREATE,
        Some(Mode::Manage) => HELP_MANAGE,
        Some(Mode::Monitor) => HELP_MONITOR,
        Some(Mode::Grow) => HELP_GROW,
        Some(Mode::Incremental) => HELP_INCR,
        _ => HELP_MISC,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Mode;

    #[test]
    fn mode_help_matches_readme_table() {
        // mode_help[] 的九个槽位：MISC==5，所以 misc 家族与候选的拆分成员共用一段。
        assert_eq!(mode_help(None), HELP_GENERAL);
        assert_eq!(mode_help(Some(Mode::AutoDetect)), HELP_GENERAL);
        assert_eq!(mode_help(Some(Mode::Assemble)), HELP_ASSEMBLE);
        assert_eq!(mode_help(Some(Mode::Build)), HELP_BUILD);
        assert_eq!(mode_help(Some(Mode::Create)), HELP_CREATE);
        assert_eq!(mode_help(Some(Mode::Manage)), HELP_MANAGE);
        assert_eq!(mode_help(Some(Mode::Monitor)), HELP_MONITOR);
        assert_eq!(mode_help(Some(Mode::Grow)), HELP_GROW);
        assert_eq!(mode_help(Some(Mode::Incremental)), HELP_INCR);
        assert_eq!(mode_help(Some(Mode::Detail)), HELP_MISC);
        assert_eq!(mode_help(Some(Mode::Stop)), HELP_MISC);
        assert_eq!(mode_help(Some(Mode::ZeroSuperblock)), HELP_MISC);
    }

    #[test]
    fn help_texts_keep_upstream_wording() {
        // Help_config 里上游自己的两处错字（critea / than）必须原样保留，
        // 否则逐字节对跑会把它当成差异。
        assert!(HELP_CONFIG.contains("If multiple critea are given,"));
        assert!(HELP_CONFIG.contains("than a device must match all of them"));
        assert!(HELP_MISC.starts_with("Usage: mdadm misc_option  devices...\n"));
        assert!(OPTION_HELP.starts_with("Any parameter that does not start with '-'"));
        assert!(HELP_CREATE.starts_with("Usage:  mdadm --create device --chunk=X"));
    }
}
