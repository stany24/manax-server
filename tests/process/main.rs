//! The program itself, as a process: how it starts, stops, survives being killed, and opens the database of an older
//! release.

#[cfg(unix)]
mod crash;
mod program;
mod startup;
#[cfg(unix)]
mod stop;
mod upgrade;
