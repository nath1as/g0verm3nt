//! Two candidate sensor checks compete for time and a finite power reserve.
use agi_model::{Budget, Goal, Model, Offer};

fn main() -> Result<(), &'static str> {
    let model = Model::replay(2, 1, [(1, false), (2, false)])?;
    let offers = [
        Offer {
            input: 3,
            cost: 1,
            ticks: 1,
        },
        Offer {
            input: 0,
            cost: 4,
            ticks: 2,
        },
    ];
    let goals = [Goal { input: 0, stake: 8 }, Goal { input: 3, stake: 2 }];
    for reserve in [0, 4, 5] {
        let budget = Budget {
            available: 5,
            reserve,
            ticks: 2,
        };
        println!(
            "Reserve {reserve}. Preview {:?}",
            model.focus(budget, &offers, &goals)?
        );
    }
    println!("Actual observations {:?}", model.evidence());
    Ok(())
}
