use aex::Trace;
use agi_model::synthesis::{Event, Journal};
use std::io::{self, BufRead, Write};
pub fn teach<T: Trace>(log: &mut Journal<T>, id: u64) -> Result<(), String> {
    if log.mind().status()?.task != Some(id) {
        log.submit(Event::Begin { id, budget: 16 })?;
    }
    let mut lines = io::stdin().lock().lines();
    println!("Task {id}. Choose a rule for four switches, shown from bit 3 to bit 0.");
    println!("Answer y or n. Type q to save your place and quit.");
    loop {
        let s = log.mind().status()?;
        let Some(q) = s.next else {
            break;
        };
        let input = q.input;
        let f = log.mind().current()?.assess()?.forecasts[input as usize];
        let show = |v: Option<bool>| match v {
            Some(true) => "yes",
            Some(false) => "no",
            None => "open",
        };
        print!(
            "Does {input:04b} fit?  {} left   classifier {}   rule {}   > ",
            s.remaining,
            show(f.anticipated),
            show(f.conditional)
        );
        io::stdout().flush().map_err(|e| e.to_string())?;
        let Some(line) = lines.next() else {
            return Ok(());
        };
        let value = match line.map_err(|e| e.to_string())?.trim() {
            "y" | "yes" | "1" => true,
            "n" | "no" | "0" => false,
            "q" | "quit" => return Ok(()),
            _ => continue,
        };
        log.submit(Event::Answer {
            revision: s.revision,
            input,
            value,
        })?;
    }
    if let Some(d) = log.mind().definitions().iter().find(|d| d.id == id) {
        println!(
            "Question {id} verified on all 16 inputs. Exact after 12 readings? {}",
            if d.anticipated { "yes" } else { "no" }
        );
        if let (Some(args), Some(op)) = (&d.arguments, d.operation) {
            println!("One explanation uses {args:?} with table {op:04b}.");
        }
    } else {
        println!("Budget exhausted. No complete definition.");
    }
    Ok(())
}
